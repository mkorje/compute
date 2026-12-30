//! compute-cuda against a stand-in for the CUDA driver, which keeps the state
//! of each process in a file.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DRIVER: &str = r##"
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static int denied(const char *what, int pid) {
    char path[4096];
    snprintf(path, sizeof path, "%s/no-%s-%d", getenv("DRIVER"), what, pid);
    return access(path, F_OK) == 0;
}
static FILE *state(int pid, const char *mode) {
    char path[4096];
    snprintf(path, sizeof path, "%s/%d", getenv("DRIVER"), pid);
    return fopen(path, mode);
}
static int get(int pid) {
    int value = -1;
    FILE *file = state(pid, "r");
    if (file) {
        if (fscanf(file, "%d", &value) != 1) abort();
        fclose(file);
    }
    return value;
}
static int turn(int pid, int from, int to) {
    if (get(pid) != from) return 1;
    FILE *file = state(pid, "w");
    fprintf(file, "%d\n", to);
    return fclose(file);
}
int cuInit(unsigned flags) { return flags; }
int cuCheckpointProcessGetState(int pid, int *value) {
    *value = get(pid);
    return *value < 0;
}
int cuCheckpointProcessLock(int pid, void *args) { return !args || turn(pid, 0, 1); }
int cuCheckpointProcessUnlock(int pid, void *args) { return !args || turn(pid, 1, 0); }
int cuCheckpointProcessCheckpoint(int pid, void *args) {
    return !args || denied("suspend", pid) || turn(pid, 1, 2);
}
int cuCheckpointProcessRestore(int pid, void *args) {
    return !args || denied("resume", pid) || turn(pid, 2, 1);
}
"##;

struct Driver(PathBuf);

impl Driver {
    /// One that knows processes 1 to 3, which run.
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("compute-cuda-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("driver.c"), DRIVER).unwrap();
        let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cuda.c");
        for (source, output, options) in [
            (
                dir.join("driver.c"),
                "libcuda.so.1",
                &["-shared", "-fPIC"][..],
            ),
            (helper, "compute-cuda", &["-Wall", "-Wextra", "-Werror"]),
        ] {
            let built = Command::new("cc")
                .args(options)
                .arg(source)
                .arg("-o")
                .arg(dir.join(output))
                .status()
                .unwrap();
            assert!(built.success());
        }
        let driver = Self(dir);
        for pid in 1..=3 {
            driver.set(pid, 0);
        }
        driver
    }

    fn set(&self, pid: u32, state: u32) {
        fs::write(self.0.join(pid.to_string()), format!("{state}\n")).unwrap();
    }

    /// The states of the three processes.
    fn states(&self) -> String {
        (1..=3)
            .map(|pid| fs::read_to_string(self.0.join(pid.to_string())).unwrap())
            .map(|state| state.trim().to_owned())
            .collect()
    }

    fn run(&self, action: &str) -> Output {
        Command::new(self.0.join("compute-cuda"))
            .args([action, "1", "2", "3"])
            // The driver has never heard of this one.
            .args((action == "suspend").then_some("4"))
            .env("LD_LIBRARY_PATH", &self.0)
            .env("DRIVER", &self.0)
            .output()
            .unwrap()
    }

    /// The exit status of a suspension and the processes it leaves parked.
    fn suspend(&self) -> (Option<i32>, String) {
        let output = self.run("suspend");
        let parked = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), parked.replace('\n', " "))
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_suspension_names_the_processes_that_it_leaves_parked() {
    let driver = Driver::new("suspend");
    assert_eq!(driver.suspend(), (Some(0), "1 2 3 ".into()));
    assert_eq!(driver.states(), "222");
    // Nothing is left to do.
    assert_eq!(driver.suspend(), (Some(0), "1 2 3 ".into()));
    assert!(driver.run("resume").status.success());
    assert_eq!(driver.states(), "000");

    // If one cannot leave the device, the others go back.
    fs::write(driver.0.join("no-suspend-2"), "").unwrap();
    assert_eq!(driver.suspend(), (Some(1), String::new()));
    assert_eq!(driver.states(), "000");
    // One of them may find no room there any more.
    fs::write(driver.0.join("no-resume-1"), "").unwrap();
    assert_eq!(driver.suspend(), (Some(1), "1 ".into()));
    assert_eq!(driver.states(), "200");
    // What was parked before stays so.
    fs::remove_file(driver.0.join("no-resume-1")).unwrap();
    driver.set(3, 2);
    assert_eq!(driver.suspend(), (Some(1), "1 3 ".into()));
    assert_eq!(driver.states(), "202");
    assert!(driver.run("resume").status.success());
    assert_eq!(driver.states(), "000");
}
