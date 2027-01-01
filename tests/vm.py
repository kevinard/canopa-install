#!/usr/bin/env python3
"""Install Canopa in a virtual machine without a network, break the result,
repair it with `canopa-install enter`, and boot it.

usage: tests/vm.py [--unencrypted] [--secure-boot enrolled|not-enrolled] ISO

ISO is written by `canopa-tools iso` with --options 'console=tty0 console=ttyS0'.
With --secure-boot it has to install apps/sbctl. The firmware is in setup mode for
`enrolled`, and has no Secure Boot for `not-enrolled`.
Needs KVM, QEMU, OVMF, mtools, and `cargo build`. It takes about 15 minutes.
"""

import argparse
import atexit
import base64
import json
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PROGRAM = Path(__file__).parent.parent / "target/debug/canopa-install"
FIRMWARE = Path("/usr/share/edk2/x64")
PASSPHRASE, USER, PASSWORD = "disk secret", "ada", "user secret"
FORGOTTEN = "forgotten secret"
LOADERS = "/efi/EFI/systemd/systemd-bootx64.efi /efi/EFI/BOOT/BOOTX64.EFI"

BREAK = """
rm /usr/bin/login
rm -r /efi/EFI/BOOT /efi/EFI/systemd
sleep 1000 &
"""
REPAIR = f"""
cps repair --yes
bootctl install --variables=yes
cps mark --stage --yes explicit apps/less
echo '{USER}:{PASSWORD}' | chpasswd
"""


class Machine:
    """A running VM and its serial console."""

    # OVMF_CODE.secboot.4m.fd instead if the firmware has Secure Boot.
    code = "OVMF_CODE.4m.fd"

    def __init__(self, work, *drives):
        console = work / "console"
        console.unlink(missing_ok=True)
        # USB 2, because OVMF often stalls on any stick behind qemu-xhci.
        self.qemu = subprocess.Popen(
            ["qemu-system-x86_64", "-machine", "q35,smm=on,accel=kvm", "-cpu", "host"]
            + ["-global", "driver=cfi.pflash01,property=secure,value=on"]
            + ["-smp", "4", "-m", "3G", "-display", "none", "-nic", "none"]
            + ["-drive", f"if=pflash,format=raw,readonly=on,file={FIRMWARE}/{self.code}"]
            + ["-drive", f"if=pflash,format=raw,file={work}/vars.fd"]
            + ["-device", "usb-ehci", "-serial", f"unix:{console},server=on,wait=off"]
            + ["-drive", f"file={work}/target.raw,if=none,id=target,format=raw,cache=unsafe"]
            + ["-device", "nvme,drive=target,serial=TARGET,bootindex=2"]
            + list(drives)
        )
        atexit.register(self.qemu.kill)
        while not console.exists():
            if self.qemu.poll() is not None:
                sys.exit("QEMU did not start")
            time.sleep(0.1)
        self.console = socket.socket(socket.AF_UNIX)
        self.console.connect(str(console))
        self.console.settimeout(1)

    def expect(self, pattern, timeout):
        text = ""
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            try:
                text += self.console.recv(65536).decode(errors="replace")
            except TimeoutError:
                continue
            if re.search(pattern, text):
                return text
        sys.exit(f"no {pattern!r} after {timeout}s in: {text[-3000:]}")

    def type(self, line):
        time.sleep(1)
        self.console.sendall(f"{line}\r".encode())

    def run(self, script, timeout=900):
        """Run a shell script and return its output, which must not fail."""
        encoded = base64.b64encode(script.encode()).decode()
        self.type("stty -echo; rm -f /run/script")
        for start in range(0, len(encoded), 200):
            self.type(f"printf %s {encoded[start:start + 200]} >> /run/script")
        # The split words keep the echoed command from matching.
        self.type("echo BE''GIN; base64 -d /run/script | sh -e; echo EN''D $?")
        text = self.expect(r"END \d+", timeout)
        output = text.split("BEGIN")[-1].rsplit("END", 1)[0].replace("\r", "").strip()
        if not text.rstrip().endswith("END 0") and "END 0" not in text:
            sys.exit(f"failed in the VM: {script}\n{output}")
        return output

    def power_off(self):
        self.type("systemctl poweroff")
        # Read to the end: a full console would block the shutdown.
        self.console.settimeout(120)
        while self.console.recv(65536):
            pass
        self.qemu.wait(10)


def log_in(machine, secret):
    if secret:
        machine.expect("(?i)passphrase", 120)
        machine.type(secret)
    machine.expect("login: ", 180)
    machine.type(USER)
    machine.expect("(?i)password", 30)
    machine.type(PASSWORD)
    machine.expect(r"\$ ", 30)
    machine.type("sudo -i")
    machine.expect("(?i)password", 30)
    machine.type(PASSWORD)
    machine.expect("# ", 30)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--unencrypted", action="store_true")
    parser.add_argument("--secure-boot", choices=["enrolled", "not-enrolled"])
    parser.add_argument("iso", type=Path)
    options = parser.parse_args()
    encryption = "#false" if options.unencrypted else f'passphrase="{PASSPHRASE}"'
    with tempfile.TemporaryDirectory(prefix="canopa-install.", dir=PROGRAM.parent) as work:
        test(Path(work), options.iso.resolve(), encryption, not options.unencrypted, options.secure_boot)
    print("vm.py: passed")


def test(work, iso, encryption, encrypted, secure_boot):
    if secure_boot == "enrolled":
        Machine.code = "OVMF_CODE.secboot.4m.fd"
    shutil.copy(FIRMWARE / "OVMF_VARS.4m.fd", work / "vars.fd")
    with open(work / "target.raw", "wb") as target:
        target.truncate(24 << 30)
    (work / "answers.kdl").write_text(
        f"""schema-version 1 kind="install-answers"
disk "/dev/disk/by-id/nvme-QEMU_NVMe_Ctrl_TARGET"
encryption {encryption}
keymap "us"
locale "en_US.UTF-8"
timezone "Europe/Paris"
hostname "canopa-test"
user "{USER}" password="{FORGOTTEN}"
kernel-options "console=tty0 console=ttyS0"
secure-boot {"#true" if secure_boot else "#false"}
"""
    )
    # A stick is larger than the medium on it.
    stick = work / "stick.qcow2"
    subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-b", iso, "-F", "raw", stick, "32G"], check=True)
    files = work / "files.img"
    subprocess.run(["mkfs.fat", "-C", "-n", "FILES", files, "262144"], check=True, stdout=subprocess.DEVNULL)
    subprocess.run(["mcopy", "-i", files, PROGRAM, work / "answers.kdl", "::"], check=True)

    print("== install from a USB stick")
    machine = Machine(
        work,
        "-drive", f"file={stick},if=none,id=medium,format=qcow2",
        "-device", "usb-storage,drive=medium,removable=on,bootindex=1",
        "-drive", f"file={files},if=none,id=files,format=raw,readonly=on",
        "-device", "virtio-blk-pci,drive=files",
    )
    machine.expect("# ", 180)
    machine.run("mkdir /run/files; mount -o ro /dev/disk/by-label/FILES /run/files; cp /run/files/canopa-install /tmp")
    disks = {disk["path"]: disk["problem"] for disk in json.loads(machine.run("/tmp/canopa-install disks --json"))}
    assert disks["/dev/nvme0n1"] is None, disks
    assert disks["/dev/sda"] == "it is in use", f"the medium could be erased: {disks}"
    output = machine.run(
        "/tmp/canopa-install apply --yes --json /run/files/answers.kdl || { tail -30 /run/canopa-install.log; false; }",
        1800,
    )
    done = json.loads(output.splitlines()[-1])
    assert done["event"] == "done" and bool(done["recovery-key"]) == encrypted, done
    assert done["secure-boot"] == secure_boot, done
    log = machine.run("cat /run/canopa-install.log")
    assert not any(secret in log for secret in filter(None, [PASSPHRASE, FORGOTTEN, done["recovery-key"]])), "the log has a secret"

    print("== break and repair it")
    unlock = f"printf %s '{PASSPHRASE}' |" if encrypted else ""
    enter = f"{unlock} /tmp/canopa-install enter /dev/nvme0n1"
    machine.run(f"{enter} -- sh -ec '{BREAK}'")
    machine.run(f"! {enter} -- cps verify --quick")
    repair = REPAIR + (f"for loader in {LOADERS}; do sbctl sign $loader; done\n" if secure_boot else "")
    quoted = repair.replace("'", "'\\''")
    print(machine.run(f"{enter} -- sh -exc '{quoted}' 2>&1"))
    machine.run(f"{enter} -- cps verify")
    machine.run(f"{enter} --subvolume @ -- cps list apps/less | grep dependency")
    # The disk is free again, whatever ran in there.
    machine.run("test ! -e /dev/mapper/canopa-install; /tmp/canopa-install disks | grep -E '^/dev/nvme0n1 .*[)]$'")
    machine.type("/tmp/canopa-install enter /dev/nvme0n1")
    if encrypted:
        machine.expect("(?i)passphrase", 30)
        machine.type(PASSPHRASE)
    machine.expect("Type exit", 30)
    machine.type("cat /etc/hostname; findmnt -no FSTYPE /efi; exit 7")
    machine.expect(r"canopa-test\s+vfat", 30)
    machine.run("test ! -e /dev/mapper/canopa-install")
    machine.power_off()

    # The recovery key must work as well as the passphrase.
    secrets = [PASSPHRASE, done["recovery-key"]] if encrypted else [None]
    for secret in secrets:
        print("== boot the disk alone")
        machine = Machine(work)
        log_in(machine, secret)
        print(
            machine.run(
                f"""
                systemctl is-system-running --wait || {{ systemctl --failed; false; }}
                test "$(stat -c '%a %U %G' /home/{USER})" = "700 {USER} {USER}"
                getent shadow root | grep -q '^root:[!*]'
                test "$(hostname)" = canopa-test
                grep -qx LANG=en_US.UTF-8 /etc/locale.conf
                test "$(readlink -f /etc/localtime)" = /usr/share/zoneinfo/Europe/Paris
                cps list apps/less | grep explicit
                cps boot list | grep '^[*].*known-good'
                cps verify
                cps upgrade --check
                """
            )
        )
        if secure_boot:
            check_secure_boot(machine, secure_boot)
        if secure_boot and secret == secrets[-1]:
            print(machine.run("cps boot rollback"))
        machine.power_off()
    if secure_boot:
        print("== boot the system from before the staged change")
        machine = Machine(work)
        log_in(machine, secrets[0])
        check_secure_boot(machine, secure_boot)
        machine.run("cps list apps/less | grep dependency")
        machine.power_off()


def check_secure_boot(machine, keys):
    """The firmware enforces the keys it has, and the system runs a signed UKI."""
    state = "enabled" if keys == "enrolled" else "disabled"
    print(
        machine.run(
            f"""
            bootctl status --no-pager 2>/dev/null | grep -i 'secure boot: {state}'
            for key in /var/lib/sbctl/keys/*/*.key; do stat -c '%a %U %n' $key | grep '^[46]00 root '; done
            for loader in {LOADERS}; do sbctl verify $loader; done
            """
        )
    )
    environments = json.loads(machine.run("cps boot measurements --json"))["environments"]
    [running] = [env for env in environments if env["is_default"]]
    assert "lockdown=integrity" in running["cmdline"], running


if __name__ == "__main__":
    main()
