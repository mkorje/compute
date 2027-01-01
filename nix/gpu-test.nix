{
  pkgs,
  module,
  hardware ? false,
  binaries ? null,
}:
let
  inherit (pkgs) lib;
  fake = pkgs.runCommandCC "test-cuda-driver" { } ''
    mkdir "$out"
    cc -shared -fPIC -o "$out/libcuda.so.1" ${./fake-cuda.c}
  '';
  foreground = pkgs.writeText "game.py" ''
    import time
    with open("/proc/self/comm", "w") as comm:
        comm.write("test-game")
    time.sleep(180)
  '';
  counter = pkgs.writeText "counter.py" ''
    import threading
    import time

    # Name a thread as libcuda does, which ignores a failure. The test
    # driver then finds this process.
    helper = threading.Thread(target=time.sleep, args=(3600,), daemon=True)
    helper.start()
    try:
        with open(f"/proc/self/task/{helper.native_id}/comm", "w") as comm:
            comm.write("cuda-test")
    except OSError:
        pass
    for step in range(1, 301):
        print(step, flush=True)
        time.sleep(0.1)
  '';
  # Stands in for GPU state that the driver parks in the job's memory.
  parked = pkgs.writeText "parked.py" ''
    import os, sys, time
    with open(f"{sys.argv[1]}/cgroup.procs", "w") as group:
        group.write("0")
    state = bytearray(b"x") * (200 << 20)
    while os.path.exists("/run/parked"):
        time.sleep(0.1)
  '';
  command = if hardware then "${binaries}/counter 300" else "${lib.getExe pkgs.python3} ${counter}";
in
pkgs.testers.runNixOSTest {
  name = if hardware then "compute-nvidia" else "compute-gpu-protocol";
  nodes.worker = {
    imports = [ module ];
    virtualisation = {
      additionalPaths = [ (if hardware then binaries else counter) ];
      memorySize = if hardware then 8192 else 2048;
      # A parked GPU job keeps its core, and the test harness itself
      # loads the guest. Leave room for a CPU job beside both.
      cores = 4;
    };
    users.users.tester.isNormalUser = true;
    services.compute = {
      worker = {
        enable = true;
        createUser = false;
        user = "tester";
        gpu.enable = true;
        criu.enable = true;
        automatic = {
          enable = true;
          gpuProcesses = [ "test-game" ];
          gpu = lib.mkIf (!hardware) {
            enable = true;
            externalPercent = 35;
            videoPercent = 10;
            reserveMiB = 512;
            maxWatts = 200;
            maxTempC = 85;
          };
          cooldown = 2;
        };
      };
    };
    hardware.graphics.enable = hardware;
    # qemu-vm forces modesetting at priority 10, which suppresses the driver.
    services.xserver.videoDrivers = lib.mkIf hardware (lib.mkOverride 5 [ "nvidia" ]);
    hardware.nvidia = lib.mkIf hardware {
      open = true;
      nvidiaSettings = false;
    };
    boot.kernelModules = lib.optionals hardware [
      "nvidia"
      "nvidia_uvm"
    ];
    environment.systemPackages = lib.optional (!hardware) (
      pkgs.writeShellScriptBin "nvidia-smi" ''
        case "$*" in
          pmon*)
            echo "# gpu pid type sm mem enc dec jpg ofa fb ccpm command"
            if test -e /run/video; then
              echo "0 4242 C 1 - 85 - - - 400 0 camera"
            elif test -e /run/decoder; then
              # The driver counts nothing for this process.
              echo "0 4242 C+G 0 - 0 0 - - 400 0 browser"
            fi
            # A process and its VRAM in MiB.
            if test -e /etc/compute-test-hog; then
              read -r pid took < /etc/compute-test-hog
              echo "0 $pid C 50 - 0 0 - - $took 0 train"
            fi
            ;;
          # Follows the free VRAM, which only this reports as lost.
          *--loop-ms*) while cat /etc/compute-test-loss 2>/dev/null || echo 8192; do sleep 0.2; done;;
          *compute-apps*)
            # A process whose state is in host memory holds none here.
            parked=$(cat /var/lib/compute-queue/*/home/parked-pid 2>/dev/null)
            ${lib.getExe pkgs.gnugrep} -sv "^''${parked:-none}," /etc/compute-test-apps || true
            ;;
          *uuid*) echo "GPU-test, $(cat /etc/compute-test-free 2>/dev/null || echo 8192)";;
          *)
            enc=0 dec=0
            if test -e /run/video; then enc=85; elif test -e /run/decoder; then dec=40; fi
            took=0
            if test -e /etc/compute-test-hog; then read -r _ took < /etc/compute-test-hog; fi
            echo "$((8192 - took)), 98, 90.25, 61.5, $enc, $dec, 8192"
            ;;
        esac
      ''
    );
    systemd.services.compute-gpu =
      if hardware then
        {
          after = [ "systemd-modules-load.service" ];
        }
      else
        {
          environment.LD_LIBRARY_PATH = "${fake}";
        };
  };
  testScript = ''
    start_all()
    worker.wait_for_unit("multi-user.target")
    worker.wait_for_unit("compute-pressure.service")
    root = "/var/lib/compute-queue"

    def user(args):
        return worker.succeed(f"runuser -u tester -- compute worker {args}").strip()

    def progress():
        return [int(line) for line in worker.succeed(f"cat {job}/log").splitlines()
                if line.isdigit()]

    def wait(command):
        try:
            worker.wait_until_succeeds(command, timeout=120)
        except Exception:
            print(worker.execute(f"cat {job}/log; journalctl -u compute-gpu.service")[1])
            raise

    with subtest("the device-restricted queue runs a counter"):
        budget = "" if ${if hardware then "True" else "False"} else "--cpus 1 --memory 256M"
        job_id = user(f"submit --gpu {budget} --criu --interval 3600 -- ${command}")
        job = f"{root}/{job_id}"
        task = f"{job}/compute/jobs/task"
        wait(f"grep -qx 10 {job}/log")
        pid = worker.succeed(f"cat {task}/pid").strip()
        worker.succeed("test $(systemctl show -P DevicePolicy compute-gpu.service) = closed")
        worker.succeed(f"grep -Eq '^CapEff:[[:space:]]+0+$' /proc/{pid}/status")

    ${lib.optionalString (!hardware) ''
      with subtest("external video activity parks GPU jobs without blocking CPU workers"):
          # High device-wide activity alone must not suspend our own work.
          t.assertIn("gpu_pct=98.0", user("mode"))
          # Nor does the monitor need a process to claim what others do. It
          # can see that the job has no video library.
          worker.succeed(f"runuser -u tester -- grep -q r-xp /proc/{pid}/maps", "touch /run/decoder")
          wait("grep -q 'reason=external-video .* external_video_pct=40.0' /run/compute-pressure/state")
          wait(f"test -e {job}/home/parked-pid")
          before = progress()
          worker.succeed("mv /run/decoder /run/video")
          wait("grep -q 'reason=external-video .* external_video_pct=85.0' /run/compute-pressure/state")
          t.assertIn("paused", user(f"inspect {job_id}"))
          t.assertIn("vram=-", user("load"))
          cpu = user("submit --cpus 1 --memory 32M --no-checkpoint -- true")
          wait(f"grep -qx completed {root}/{cpu}/result")
          t.assertEqual(progress(), before)
          worker.succeed("rm /run/video")
          wait(f"grep -qx {before[-1]+5} {job}/log")
          worker.fail(f"test -e {task}/current")

      with subtest("VRAM that others take at once parks a GPU job before the next sample"):
          worker.wait_until_succeeds("pgrep -f '[n]vidia-smi .*--loop-ms'", timeout=60)
          # What the job holds stays the same, so others took the rest.
          worker.succeed(f"echo '{pid}, 100' > /etc/compute-test-apps")
          prior = int(worker.succeed(f"grep -c 'suspended in memory' {job}/log"))
          worker.succeed("echo 100 > /etc/compute-test-loss")
          wait("grep -q 'reason=vram-reserve' /run/compute-pressure/state")
          wait(f"test $(grep -c 'suspended in memory' {job}/log) -gt {prior}")
          before = progress()
          worker.succeed("rm /etc/compute-test-loss /etc/compute-test-apps")
          wait(f"grep -qx {before[-1]+5} {job}/log")
    ''}
    prior = int(worker.succeed(f"grep -c 'suspended in memory' {job}/log || true"))
    with subtest("foreground activity parks the GPU without a disk image"):
        worker.succeed("systemd-run --unit=test-game --uid=tester ${lib.getExe pkgs.python3} ${foreground}")
        wait(f"test $(grep -c 'suspended in memory' {job}/log) -ge {prior+1}")
        worker.succeed(f"grep -q 'released GPU state' {job}/log")
        worker.fail(f"test -e {task}/current")
        ${
          if hardware then
            ''
              worker.fail(f"grep -qs /dev/nvidia /proc/{pid}/maps || readlink /proc/{pid}/fd/* | grep -q /dev/nvidia")
            ''
          else
            ''
              worker.succeed(f"test $(cat {job}/home/parked-pid) = {pid}")
            ''
        }
        # Clear the foreground condition and verify automatic resume first.
        before = progress()
        worker.succeed("systemctl stop test-game.service")
        wait(f"grep -qx {before[-1]+5} {job}/log")
        worker.succeed("systemd-run --unit=test-game --uid=tester ${lib.getExe pkgs.python3} ${foreground}")
        wait(f"test $(grep -c 'suspended in memory' {job}/log) -ge {prior+2}")
        before = progress()
        user("pause --gpu")
        worker.succeed("systemctl stop test-game.service")
        wait("grep -qE '^action=(run|throttle) ' /run/compute-pressure/state")
        # The job would go on within a second of that.
        worker.succeed("sleep 3")
        t.assertEqual(before, progress())
        user("resume")
        wait(f"grep -qx {before[-1]+5} {job}/log")
        worker.fail(f"test -e {task}/current")

    mib = 1 << 20
    apps = "/etc/compute-test-apps"
    free = "/etc/compute-test-free"
    ${lib.optionalString (!hardware) ''
      with subtest("GPU state stays on the device until host memory can take it"):
          # The test driver reports 64 GiB of VRAM for the job, beyond the guest's RAM.
          worker.succeed(f"echo '{pid}, 65536' > {apps}")
          wait(f"grep -qx {65536 * mib} {job}/vram_bytes")
          group = "/sys/fs/cgroup/compute.slice/compute-gpu.service/workload"
          worker.succeed(f"grep -qx {(256 + 65536 + 64) * mib} {group}/memory.max")
          t.assertIn("free_memory=0 ", user("load"))
          user("pause --gpu")
          wait(f"grep -q 'GPU state stays on the device: needs 64.0 GiB of host RAM' {job}/log")
          t.assertIn("GPU state on the device", user(f"status {job_id}"))
          worker.fail(f"test -e {job}/home/parked-pid")
          worker.succeed(f"echo '{pid}, 100' > {apps}")
          wait(f"test -e {job}/home/parked-pid")
          worker.fail(f"test -e {job}/gpu_held")
          # What is parked counts as held now, but not as the job's own.
          worker.succeed(
              "touch /run/parked",
              f"systemd-run --unit=test-parked ${lib.getExe pkgs.python3} ${parked} {group}",
          )
          wait(f"test $(cat {job}/held_bytes) -gt {200 * mib}")
          worker.succeed("rm /run/parked")
          wait(f"test $(cat {job}/held_bytes) -lt {100 * mib}")
          worker.succeed(f"test $(cat {job}/peak_held_bytes) -lt {100 * mib}", f"test -e {job}/gpu_parked")

      with subtest("a stop that the disk has no room for leaves parked state parked until the pause ends"):
          before = progress()
          # Leave less than the job's 256 MiB image beyond the reserve.
          size, avail = map(int, worker.succeed(f"df -B1 --output=size,avail {root} | tail -n 1").split())
          filler = avail - max(size // 20, 64 * mib) - 100 * mib
          worker.succeed(f"fallocate -l {filler} /var/lib/filler")
          user("pause")
          wait(f"grep -q 'cannot checkpoint for pause (insufficient disk space' {job}/log")
          worker.succeed("sleep 2", f"test $(cat {job}/home/parked-pid) = {pid}", f"test -e {job}/gpu_parked")
          t.assertEqual(before, progress())
          worker.succeed("rm /var/lib/filler")
          user("resume")
          wait(f"grep -qx {before[-1]+5} {job}/log")
          wait(f"test ! -e {job}/gpu_parked")
          worker.succeed(f"test ! -e {job}/home/parked-pid", f"rm {apps}")
          worker.fail(f"test -e {task}/current")
          worker.succeed(f"grep -qx {65536 * mib} {job}/peak_vram_bytes")
    ''}

    with subtest("CPU load from system services throttles compute"):
        worker.succeed(
            "systemd-run --unit=test-load ${pkgs.bash}/bin/sh -c"
            " '${pkgs.coreutils}/bin/yes > /dev/null & ${pkgs.coreutils}/bin/yes > /dev/null'"
        )
        wait("grep -q 'action=throttle mode=background reason=foreground-load cpu_pct=50 ' /run/compute-pressure/state")
        worker.succeed("systemctl stop test-load.service")
        wait("grep -q 'action=run' /run/compute-pressure/state")

    with subtest("the queue captures GPU state during guest shutdown and restores after boot"):
        prior = int(worker.succeed(f"grep -c 'suspended in memory' {job}/log"))
        user("pause --gpu")
        wait(f"test $(grep -c 'suspended in memory' {job}/log) -ge {prior+1}")
        boot = worker.succeed("cat /proc/sys/kernel/random/boot_id")
        worker.shutdown()
        worker.start()
        worker.wait_for_unit("multi-user.target")
        t.assertNotEqual(boot, worker.succeed("cat /proc/sys/kernel/random/boot_id"))
        t.assertIn("Queue paused", user("status"))
        user("resume")
        wait(f"grep -q 'restored the job from its last CRIU checkpoint' {job}/log")
        worker.succeed(f"grep -qx {pid} {task}/current/cuda", f"test -d {task}/current/work")
        wait(f"grep -qx completed {job}/result")
        t.assertEqual(progress(), list(range(1, 301)))
        worker.fail(f"test -e {job}/home/parked-pid")
        worker.fail(f"test -e {job}/gpu_parked")

    ${lib.optionalString (!hardware) ''
      with subtest("a plain GPU job parks only once host memory can take its state"):
          plain_id = user("submit --gpu --cpus 1 --memory 128M --no-checkpoint -- ${command}")
          plain = f"{root}/{plain_id}"
          wait(f"grep -qx 10 {plain}/log")
          procs = "/sys/fs/cgroup/compute.slice/compute-gpu.service/workload/cgroup.procs"
          worker.succeed(f"echo \"$(head -n 1 {procs}), 65536\" > {apps}")
          wait(f"grep -qx {65536 * mib} {plain}/vram_bytes")
          user("pause --gpu")
          wait(f"grep -q 'GPU state stays on the device' {plain}/log")
          t.assertIn("GPU state on the device", user(f"status {plain_id}"))
          worker.fail(f"test -e {plain}/home/parked-pid")
          worker.succeed(f"echo \"$(head -n 1 {procs}), 100\" > {apps}")
          wait(f"test -e {plain}/home/parked-pid")

      with subtest("parked GPU state waits for VRAM and retries a driver that runs out"):
          # 600 MiB free leaves 88 MiB beyond the 512 MiB reserve, short of 100 MiB.
          worker.succeed(f"echo 600 > {free}")
          user("resume")
          wait(f"runuser -u tester -- compute worker status {plain_id} | grep -q 'GPU state in host memory (needs 0.1 GiB of VRAM'")
          worker.succeed(f"test -e {plain}/home/parked-pid")
          worker.succeed("touch /etc/compute-test-oom", f"rm {free}")
          wait(f"grep -q CUDA_ERROR_OUT_OF_MEMORY {plain}/gpu_wait")
          worker.succeed(f"test -e {plain}/home/parked-pid", "rm /etc/compute-test-oom")
          wait(f"grep -qx completed {plain}/result")
          # The test driver says that the GPU draws 90 W.
          worker.succeed(f"test $(cat {plain}/gpu_energy_j) -ge 90")
          worker.fail(f"test -e {plain}/home/parked-pid")
          worker.fail(f"test -e {plain}/gpu_wait")

      with subtest("a plain job that is paused by itself makes way for a pause of the GPU"):
          second_id = user("submit --gpu --cpus 1 --memory 128M --no-checkpoint -- ${command}")
          second = f"{root}/{second_id}"
          wait(f"grep -qx 10 {second}/log")
          worker.succeed(f"echo \"$(head -n 1 {procs}), 100\" > {apps}")
          wait(f"grep -qx {100 * mib} {second}/vram_bytes")
          user(f"pause {second_id}")
          wait(f"grep -q 'suspended in memory' {second}/log")
          worker.fail(f"test -e {second}/home/parked-pid")
          user("pause --gpu")
          wait(f"test -e {second}/home/parked-pid")
          user("resume")
          worker.succeed("sleep 2", f"test -e {second}/home/parked-pid")
          user(f"resume {second_id}")
          wait(f"test ! -e {second}/home/parked-pid")
          wait(f"grep -q 'compute: resumed' {second}/log")

      with subtest("a plain job makes way for others while the monitor holds all jobs"):
          user("mode disabled")
          wait(f"test $(grep -c 'suspended in memory' {second}/log) = 2")
          worker.succeed("sleep 2")
          worker.fail(f"test -e {second}/home/parked-pid")
          worker.succeed("touch /run/video")
          wait("grep -q 'action=hold .* reason=disabled .* gpu_wanted=yes' /run/compute-pressure/state")
          wait(f"test -e {second}/home/parked-pid")
          worker.succeed("rm /run/video")
          user("mode default")
          wait(f"test $(grep -c 'compute: resumed' {second}/log) = 2")
          worker.fail(f"test -e {second}/home/parked-pid")

      with subtest("a job waiting for VRAM can be cancelled"):
          # A full pause leaves the state on the device until someone wants the
          # GPU.
          user("pause")
          wait(f"test $(grep -c 'suspended in memory' {second}/log) = 3")
          worker.fail(f"test -e {second}/home/parked-pid")
          user("pause --gpu")
          wait(f"test -e {second}/home/parked-pid")
          worker.succeed(f"echo 600 > {free}")
          user("resume")
          wait(f"test -e {second}/gpu_wait")
          user(f"cancel {second_id}")
          wait(f"grep -qx cancelled {second}/result")
          worker.succeed(f"rm {free} {apps}")

      with subtest("a job with a recent image gives up VRAM that host memory cannot take"):
          third_id = user("submit --gpu --cpus 1 --memory 128M --criu --interval 3600 -- ${command}")
          third = f"{root}/{third_id}"
          wait(f"grep -qx 10 {third}/log")
          process = worker.succeed(f"cat {third}/compute/jobs/task/pid").strip()

          def available():
              return int(worker.succeed("awk '/^MemAvailable:/ {print $2}' /proc/meminfo")) // 1024

          def run_short():
              # Leave 200 MiB less than the monitor keeps free.
              suspended = f"$(grep -c 'suspended in memory' {third}/log)"
              before = worker.succeed(f"echo {suspended}").strip()
              worker.succeed(f"fallocate -l {available() - 512 + 200}M /run/hoard/file")
              wait(f"test {suspended} -gt {before}")

          # Without an image, its VRAM waits for memory.
          worker.succeed("mkdir /run/hoard", "mount -t tmpfs -o size=2G hoard /run/hoard")
          worker.succeed(f"echo '{process}, 400' > {apps}")
          wait(f"grep -qx {400 * mib} {third}/vram_bytes")
          run_short()
          user("pause --gpu")
          worker.succeed("sleep 2", f"test -e /proc/{process}")
          worker.fail(f"test -e {third}/home/parked-pid")
          worker.succeed("rm /run/hoard/file")
          wait(f"test -e {third}/home/parked-pid")
          user("resume")
          wait(f"test ! -e {third}/home/parked-pid")
          user(f"checkpoint {third_id}")
          wait(f"grep -q 'manual checkpoint complete' {third}/log")
          # The guest never has room for so much, so the job could not return.
          worker.succeed(f"echo '{process}, 65536' > {apps}")
          wait(f"grep -qx {65536 * mib} {third}/vram_bytes")
          user("pause --gpu")
          wait(f"test -e {third}/gpu_held")
          worker.succeed("sleep 2", f"test -e /proc/{process}")
          user("resume")
          wait(f"test ! -e {third}/gpu_held")
          worker.succeed(f"echo '{process}, 400' > {apps}")
          wait(f"grep -qx {400 * mib} {third}/vram_bytes")
          # Something else takes all but 300 MiB of what compute may use.
          worker.succeed(f"fallocate -l {available() - 512 - 300}M /run/hoard/file")
          user("pause --gpu")
          wait(f"grep -q 'stopped to free its VRAM, since host memory cannot take it (needs 0.4 GiB' {third}/log")
          # Its cgroup is emptied just after that line.
          wait(f"test ! -e /proc/{process}")
          worker.fail(f"test -e {third}/home/parked-pid")
          t.assertIn("paused", user(f"status {third_id}"))
          user("resume")
          worker.succeed("sleep 2", f"test -e {third}/vram_bytes")
          worker.fail(f"grep -q 'restored the job from its last CRIU checkpoint' {third}/log")
          worker.succeed("rm /run/hoard/file")
          wait(f"grep -q 'restored the job from its last CRIU checkpoint' {third}/log")
          wait(f"test ! -e {third}/gpu_parked")
          # Nobody wants its VRAM at first.
          run_short()
          worker.succeed("sleep 2", f"test -e /proc/{process}")
          user("pause --gpu")
          wait(f"test $(grep -c 'stopped to free its VRAM' {third}/log) = 2")
          wait(f"test ! -e /proc/{process}")
          user("resume")
          worker.succeed(f"rm {apps} /run/hoard/file")
          wait(f"test $(grep -c 'restored the job from its last CRIU checkpoint' {third}/log) = 2")
          wait(f"grep -qx completed {third}/result")
          steps = [int(line) for line in worker.succeed(f"cat {third}/log").splitlines() if line.isdigit()]
          # It repeats what it did after the image, and leaves nothing out.
          t.assertEqual(sorted(set(steps)), list(range(1, 301)))
          t.assertGreater(len(steps), 300)

      with subtest("a job that takes nearly all VRAM learns why it is parked"):
          greedy_id = user("submit --gpu --cpus 1 --memory 128M --criu --interval 3600 -- ${command}")
          greedy = f"{root}/{greedy_id}"
          wait(f"grep -qx 10 {greedy}/log")
          worker.succeed(f"echo $(cat {greedy}/compute/jobs/task/pid) 7900 > /etc/compute-test-hog")
          wait(f"test -e {greedy}/home/parked-pid")
          # The device has 8 GiB, of which 512 MiB are kept free.
          why = "parked, since the job took 7.7 GiB of VRAM and only 7.5 GiB fit"
          wait(f"grep -q '{why}' {greedy}/log")
          worker.succeed("sleep 3", f"test $(grep -c '{why}' {greedy}/log) = 1")
          user(f"cancel {greedy_id}")
          wait(f"grep -qx cancelled {greedy}/result")
          worker.succeed("rm /etc/compute-test-hog")
          wait("grep -q '^action=run' /run/compute-pressure/state")

      with subtest("a job whose VRAM is taken before it starts never starts"):
          # Submission checks the VRAM too, so it goes before the queue resumes.
          user("pause")
          big_id = user("submit --vram 256M --cpus 1 --memory 64M --no-checkpoint -- true")
          big = f"{root}/{big_id}"
          # 88 MiB remain beyond the 512 MiB reserve, short of 256 MiB.
          worker.succeed(f"echo 600 > {free}")
          user("resume")
          wait(f"grep -q 'could not start: insufficient free VRAM at launch' {big}/log")
          wait(f"grep -qx 'failed to start (insufficient free VRAM at launch)' {big}/result")
          worker.fail(f"test -e {big}/started")
          worker.succeed(f"rm {free}")
    ''}
  '';
}
