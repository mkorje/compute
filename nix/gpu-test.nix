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
    import time
    for step in range(1, 301):
        print(step, flush=True)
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
      cores = 2;
    };
    users.users.tester.isNormalUser = true;
    services.compute = {
      enable = true;
      queue = {
        user = "tester";
        gpu = true;
        criu = true;
        automatic = {
          enable = true;
          gpuProcesses = [ "test-game" ];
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
      pkgs.writeShellScriptBin "nvidia-smi" "echo GPU-test, 8192"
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
        return worker.succeed(f"runuser -u tester -- compute {args}").strip()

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
        job_id = user("submit --gpu --criu --interval 3600 -- ${command}")
        job = f"{root}/{job_id}"
        task = f"{job}/compute/jobs/task"
        wait(f"grep -qx 10 {job}/log")
        pid = worker.succeed(f"cat {task}/pid").strip()
        worker.succeed("test $(systemctl show -P DevicePolicy compute-gpu.service) = closed")
        worker.succeed(f"grep -Eq '^CapEff:[[:space:]]+0+$' /proc/{pid}/status")

    with subtest("foreground activity parks the GPU without a disk image"):
        worker.succeed("systemd-run --unit=test-game --slice=user.slice --uid=tester ${lib.getExe pkgs.python3} ${foreground}")
        wait(f"grep -q 'suspended in memory' {job}/log")
        worker.succeed(f"grep -q 'released GPU state' {job}/log")
        worker.fail(f"test -e {task}/current")
        ${
          if hardware then
            ''
              worker.fail(f"grep -qs /dev/nvidia /proc/{pid}/maps || readlink /proc/{pid}/fd/* | grep -q /dev/nvidia")
            ''
          else
            ''
              worker.succeed(f"test $(cat {root}/parked-pid) = {pid}")
            ''
        }
        # Clear the foreground condition and verify automatic resume first.
        before = progress()
        worker.succeed("systemctl stop test-game.service")
        wait(f"grep -qx {before[-1]+5} {job}/log")
        worker.succeed("systemd-run --unit=test-game --slice=user.slice --uid=tester ${lib.getExe pkgs.python3} ${foreground}")
        wait(f"test $(grep -c 'suspended in memory' {job}/log) -ge 2")
        before = progress()
        user("pause --gpu")
        worker.succeed("systemctl stop test-game.service")
        wait("test ! -e /run/compute-pressure/paused")
        t.assertEqual(before, progress())
        user("resume")
        wait(f"grep -qx {before[-1]+5} {job}/log")
        worker.fail(f"test -e {task}/current")

    with subtest("the queue captures GPU state during guest shutdown and restores after boot"):
        user("pause --gpu")
        wait(f"test $(grep -c 'suspended in memory' {job}/log) -ge 3")
        boot = worker.succeed("cat /proc/sys/kernel/random/boot_id")
        worker.shutdown()
        worker.start()
        worker.wait_for_unit("multi-user.target")
        t.assertNotEqual(boot, worker.succeed("cat /proc/sys/kernel/random/boot_id"))
        t.assertIn("Queue paused", user("status"))
        user("resume")
        wait(f"grep -q 'restored the job from its last CRIU checkpoint' {job}/log")
        worker.succeed(f"grep -qx {pid} {task}/current/cuda")
        wait(f"grep -qx completed {job}/result")
        t.assertEqual(progress(), list(range(1, 301)))
        worker.fail(f"test -e {root}/parked-pid")
  '';
}
