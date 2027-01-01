"""Tests of what Exo uses. Run with `python3 -m unittest -v`, after building and signing the release binary."""

import concurrent.futures
import os
import shutil
import tempfile
import time
import unittest

from fc import Vm

WRITE_FILES = "head -c 300000000 /dev/urandom > data; sha256sum data > sums; sync"


HOLD_MEMORY = """
const {createHash, randomFillSync} = require("crypto"), {writeFileSync, renameSync} = require("fs");
const data = Buffer.allocUnsafe(700 << 20);
for (let i = 0; i < 700; i++) randomFillSync(data, i << 20, 1 << 20);
const save = name => {
  writeFileSync("temporary", createHash("sha256").update(data).digest("hex"));
  renameSync("temporary", name);
};
process.on("SIGUSR2", () => save("second"));
setInterval(() => {}, 1000);
save("first");
"""


class FirecrackerTest(unittest.TestCase):
    def test_commands_run_without_privileges(self):
        with Vm() as vm:
            vm.config().boot()
            self.assertIn("uid=10001", vm.run("id"))
            with self.assertRaisesRegex(RuntimeError, "Permission denied"):
                vm.run("mkdir -p /world")

    def test_vcpus_work_in_parallel(self):
        with Vm() as vm:
            vm.config(vcpus=4).boot()
            loop = "i=0; while [ $i -lt 3000000 ]; do i=$((i+1)); done"
            start = time.time()
            vm.run(loop)
            one = time.time() - start
            start = time.time()
            vm.run(f"for n in 1 2 3 4; do ({loop}) & done; wait")
            self.assertLess(time.time() - start, one * 2)

    def test_all_vcpus_start_every_time(self):
        with Vm(disk_gib=1) as vm:
            vm.config(vcpus=os.cpu_count(), mem=512, args="maxcpus=1")
            # As in Exo's sandbox: without notifications about the time zone, every log line takes a
            # lock for writing.
            vm.launcher = ["/usr/bin/sandbox-exec", "-p", """(version 1) (allow default)
                (deny mach-lookup (global-name "com.apple.system.notification_center"))"""]
            for _ in range(60):
                vm.boot()
                vm.stop()

    def test_pause_stops_the_guest(self):
        with Vm() as vm:
            vm.config().boot()
            vm.run("(while true; do echo x >> ticks; sleep 0.01; done) > /dev/null 2>&1 &")
            time.sleep(0.2)
            vm.pause()
            time.sleep(1)
            vm.resume()
            self.assertLess(int(vm.run("wc -l < ticks")), 80)
            self.assertIn("ok", vm.run("sleep 0.1; echo ok"))

    def snapshot_chain(self, vcpus, rounds, **config):
        """Suspends into a snapshot and resumes in a new process again and again, as Exo does."""
        with Vm() as vm:
            vm.config(vcpus=vcpus, **config).boot()
            vm.run("mkdir -p /tmp/m; head -c 100000000 /dev/urandom > /dev/shm/a; sha256sum /dev/shm/a > /dev/shm/sum")
            vm.run(WRITE_FILES)
            vm.run("(while true; do echo x >> ticks; sleep 0.05; done) > /dev/null 2>&1 & echo $! > pid")
            times = []
            for number in range(rounds):
                vm.run(f"head -c 5000000 /dev/urandom > /dev/shm/{number}; sha256sum /dev/shm/{number} >> /dev/shm/sum")
                start = time.time()
                vm.pause()
                vm.snapshot()
                saved = time.time()
                vm.stop()
                stopped = time.time()
                vm.spawn()
                vm.load()
                vm.run("true")
                times.append((saved - start, time.time() - stopped))
                vm.run("kill -0 $(cat pid); sha256sum -c /dev/shm/sum sums")
                before = int(vm.run("wc -l < ticks"))
                time.sleep(0.3)
                self.assertGreater(int(vm.run("wc -l < ticks")), before)
                self.assertEqual(int(vm.run("nproc")), vcpus)
            print(f"\n  {vcpus} vCPUs: (suspend, resume) in s:", [f"{a:.3f}, {b:.3f}" for a, b in times])

    def test_snapshot_chain(self):
        self.snapshot_chain(1, 3)

    def test_snapshot_chain_with_4_vcpus(self):
        self.snapshot_chain(4, 5)

    def test_interrupt_state_after_a_restore(self):
        """A snapshot of a restored VM has the interrupt state of that moment, not of its first snapshot."""
        with Vm() as vm:
            vm.config(args="exo_allow_guest_root=1").boot()

            def turn_cpu1(value):
                vm.run(f"root-bash -pc 'echo {value} > /sys/devices/system/cpu/cpu1/online'")

            def restart():
                vm.pause()
                vm.snapshot()
                vm.stop()
                vm.spawn()
                vm.load()

            def signals():
                """How many interrupts CPU 1 got from other CPUs."""
                return int(vm.run("awk '/^IPI/ {sum += $3} END {print sum}' /proc/interrupts"))

            # A CPU that is off does not take interrupts.
            turn_cpu1(0)
            restart()
            turn_cpu1(1)
            restart()
            before = signals()
            vm.run("for i in $(seq 50); do taskset -c 1 sleep 0.001; done")
            self.assertGreater(signals(), before)

    def test_snapshot_forks(self):
        """One snapshot starts several VMs, each with its own memory and disks."""
        with Vm() as vm:
            vm.config().boot()
            vm.run("echo original > /dev/shm/name")
            vm.pause()
            vm.snapshot()
            vm.stop()

            def fork(number):
                directory = tempfile.mkdtemp(prefix="fc", dir="/tmp")
                try:
                    for name in ["overlay.ext4", "workspace.ext4", "memory", "state"]:
                        os.system(f"cp -c {vm.dir}/{name} {directory}/{name}")
                    # The state has the absolute paths of the disks.
                    with Vm(directory) as copy:
                        copy.spawn()
                        copy.api(
                            "PUT",
                            "/snapshot/load",
                            {
                                "snapshot_path": "state",
                                "mem_backend": {"backend_type": "File", "backend_path": "memory"},
                                "track_dirty_pages": True,
                            },
                        )
                        for name in ["overlay", "workspace"]:
                            copy.api("PATCH", f"/drives/{name}", {"drive_id": name, "path_on_host": f"{directory}/{name}.ext4"})
                        copy.resume()
                        copy.run(f"grep -q original /dev/shm/name; echo {number} > /dev/shm/name; echo {number} > file; sync")
                        return copy.run("cat /dev/shm/name file").split()
                finally:
                    shutil.rmtree(directory)

            with concurrent.futures.ThreadPoolExecutor(4) as pool:
                self.assertEqual(list(pool.map(fork, range(4))), [[str(n)] * 2 for n in range(4)])

    def test_free_memory_returns_to_macos(self):
        with Vm() as vm:
            vm.config(mem=3072, balloon=True).boot()
            vm.run("head -c 1200000000 /dev/zero | tr '\\0' x > /dev/shm/a")
            full = vm.usage()
            self.assertGreater(full, 1200)
            vm.run("rm /dev/shm/a")
            deadline = time.time() + 15
            while vm.usage() > 500 and time.time() < deadline:
                time.sleep(0.2)
            print(f"\n  {full:.0f} MiB while used, {vm.usage():.0f} MiB after")
            self.assertLess(vm.usage(), 500)
            vm.run(WRITE_FILES + "; sha256sum -c sums")

    def test_balloon_takes_and_gives_back_memory(self):
        with Vm() as vm:
            vm.config(mem=1024, balloon=True).boot()
            available = "awk '/MemAvailable/ {print int($2/1024)}' /proc/meminfo"
            before = int(vm.run(available))
            vm.api("PATCH", "/balloon", {"amount_mib": 400})
            time.sleep(2)
            self.assertLess(int(vm.run(available)), before - 350)
            self.assertGreaterEqual(vm.api("GET", "/balloon/statistics")["actual_mib"], 390)
            vm.api("PATCH", "/balloon", {"amount_mib": 0})
            deadline = time.time() + 15
            while int(vm.run(available)) <= before - 50 and time.time() < deadline:
                time.sleep(0.2)
            self.assertGreater(int(vm.run(available)), before - 50)

    def test_memory_hotplug(self):
        with Vm() as vm:
            vm.config(mem=512, hotplug=1024, dirty=False).boot()
            total = "awk '/MemTotal/ {print int($2/1024)}' /proc/meminfo"
            before = int(vm.run(total))
            vm.api("PATCH", "/hotplug/memory", {"requested_size_mib": 1024})
            time.sleep(2)
            self.assertGreater(int(vm.run(total)), before + 950)
            # More than the memory it started with, held by a process.
            vm.run(f"cat > hold.js <<'END'\n{HOLD_MEMORY}END")
            vm.run("node hold.js > /dev/null 2>&1 & while [ ! -e first ]; do sleep 0.1; done; echo $! > pid")
            vm.pause()
            vm.snapshot()
            vm.stop()
            vm.spawn()
            vm.load(dirty=False)
            vm.run("kill -USR2 $(cat pid); while [ ! -e second ]; do sleep 0.1; done; cmp first second; kill $(cat pid)")
            vm.api("PATCH", "/hotplug/memory", {"requested_size_mib": 0})
            time.sleep(3)
            self.assertLess(int(vm.run(total)), before + 300)


if __name__ == "__main__":
    unittest.main()
