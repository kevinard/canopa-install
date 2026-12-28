# canopa-install

Install Canopa on a disk from its live medium, or repair an installed system from
it. Neither needs a network. The medium comes from
[`canopa-tools iso`](https://github.com/kevinard/canopa-tools/blob/main/docs/iso.md),
which puts the signed packages in `/install`.

```sh
canopa-install                      # ask what to install, then install it
canopa-install apply answers.kdl    # install from a file
canopa-install disks                # list the disks, and why one can't be used
canopa-install enter /dev/nvme0n1   # open a shell in the system on a disk
```

Installing erases a whole disk, and asks you to type the disk's name first. The
machine needs UEFI and a disk of at least 16 GiB.

## What it sets up

- A 1 GiB EFI system partition with systemd-boot, and one Btrfs volume with
  separate subvolumes for `/`, `/var`, `/home` and CPS boot environments.
- LUKS2 encryption, unless you turn it off. It prints a recovery key at the end,
  which also unlocks the disk.
- The packages of the medium, your keyboard layout, language, time zone and
  hostname, and one user in the `wheel` group, who can use `sudo`. `root`
  can't log in with a password.

The installed system has the medium's package catalog in `/var/lib/cps`, but no
mirror. Until you configure one, it can't download updates or other packages.

## Repair an installed system

`canopa-install enter DISK` asks for the disk's passphrase or recovery key, mounts
the system that boots next as it is when it runs, and opens a root shell in it.
Type `exit` to unmount and lock the disk. The live system's keyboard layout
applies, so run `loadkeys fr` first if yours is French.

| Problem | In the shell |
| --- | --- |
| Damaged or missing files | `cps verify`, then `cps repair` |
| The last upgrade broke something | `cps boot rollback` |
| The firmware no longer finds the system | `bootctl install --variables=yes` |
| A forgotten password | `passwd USER` |

`cps repair` takes packages from the medium when the system has no mirror. The
medium must have the same versions as the system.

When a file that the system needs to boot is damaged, `cps repair` leaves the
running files alone and prints `Prepared recovery root DIRECTORY`. Copy the files
that it listed from there, and check the result:

```sh
cp -a DIRECTORY/usr/lib/systemd/systemd /usr/lib/systemd/
cps verify
```

- `enter DISK -- COMMAND` runs one command instead of a shell, and exits with its
  status.
- `--subvolume PATH` enters another root of the disk, such as `@`. Without a
  readable boot entry you have to choose one, and `enter` lists them.
- A passphrase can also come from standard input.

## Answers file

```kdl
schema-version 1 kind="install-answers"
disk "/dev/disk/by-id/nvme-Example_SSD_S1234"
encryption passphrase="correct horse"
keymap "fr"
locale "fr_FR.UTF-8"
timezone "Europe/Paris"
hostname "canopa"
user "ada" password="battery staple"
```

| Setting | Meaning |
| --- | --- |
| `disk` | A whole disk. A name from `/dev/disk/by-id` always means the same one |
| `encryption` | `encryption #false` turns it off. Without this line the disk is encrypted |
| `kernel-options` | Optional. More kernel arguments, such as `"console=ttyS0"` |

Leave out `passphrase` or `password` to be asked for them. `apply -` reads the
answers from standard input, so that passwords need not be in a file.

`apply --dry-run` checks the answers and the disk, and changes nothing. `apply
--yes` erases the disk without asking.

## For other programs

`disks --json` prints an array. A disk with a `problem` can't be used:

```json
[{"path": "/dev/nvme0n1", "size": 512110190592, "model": "Example SSD", "serial": "S1234", "problem": null}]
```

`apply --json` never asks anything and prints one object per line:

| `event` | Other fields |
| --- | --- |
| `checked` | `disk`. Only with `--dry-run` |
| `step` | `step`: `partition`, `encrypt`, `format`, `install-packages`, `configure` or `install-boot-loader` |
| `done` | `recovery-key`, or `null` without encryption |
| `error` | `message`, and `log` with the path of the log if the installation had begun |

The exit status is 0 on success and 1 on an error. The log,
`/run/canopa-install.log`, has the output of every command and no passwords.

## Develop

```sh
cargo test
cargo build
tests/vm.py canopa.iso    # install in a virtual machine, repair the result and boot it
```

`tests/vm.py` needs a medium built with `--options 'console=tty0 console=ttyS0'`.
CI doesn't run it.
