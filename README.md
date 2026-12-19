# tetron-amttui

Terminal UI for machines with Intel AMT (vPro). It reads the state of a machine, switches its power, opens its text console and starts it from an ISO, all over the network, also when the machine is off or its system is broken. It uses [`meshcmd`](https://github.com/Ylianst/MeshCommander) for the connections.

Website: [tetronos.github.io/tetron-amttui](https://tetronos.github.io/tetron-amttui/). The [howto](https://tetronos.github.io/tetron-amttui/howto.html) explains everything from setting up AMT to a remote install.

Early version. Tested with one machine, an Intel NUC 13 Pro (AMT 16.1).

## What it does

| Screen | Content |
|---|---|
| Machines | your list, with state and addresses. Add, edit, scan a network |
| Info | model, BIOS, CPU, memory, disks, last events |
| Console | Serial-over-LAN: boot menu, kernel messages, login. Reconnects by itself |
| Media | start the machine from an ISO (IDE-R) |
| Events | the AMT event log, with a filter |

Screen: `w` starts MeshCommander and opens the real screen of the machine (KVM) in a browser, for one of your [tetron](https://tetronos.github.io/tetron/) networks or the local network. Without a monitor, the program can switch a graphics output on over SSH.

Power: on, off, cycle, reset, and once from network, disk or BIOS setup.

- It starts read-only. `u` unlocks changes, and every change asks first.
- A machine is recognised by its TLS certificate. The password is only sent if it matches.
- AMT often goes away for a short time, mostly after a power change. The program looks for it again, also at its other addresses.
- Passwords come from private files. They are never accepted on the command line and never logged.

## Install

With the [tetronos apt repository](https://tetronos.github.io/apt/): `sudo apt install tetron-amttui`. Binaries are on the [releases page](https://github.com/tetronos/tetron-amttui/releases). The package contains `meshcmd`. The binaries offer to download it at the first start, with a fixed checksum.

## Build and run

Needs Rust, `curl` and `openssl`. `meshcmd` 1.2.5 is downloaded at the first start if you agree, or give its place with `--meshcmd FILE`.

```
cargo build --release
target/release/tetron-amttui                        # `a` adds the first machine
target/release/tetron-amttui boot NAME IMAGE.iso    # start a machine from an image, without the screens
target/release/tetron-amttui --help
```

AMT must be activated and have a password. The list of machines is `~/.config/tetron-amttui/hosts.toml`.

## Limits

- `meshcmd` can not serve images of 2 GiB or more, so they are refused. [tetron-netboot](https://github.com/tetronos/tetron-netboot) makes a small image that gets the rest over HTTP.
- IDE-R is slow, about 400 KB/s.
- No entry of a user consent code.
- The remote screen (KVM) is shown by MeshCommander in a browser, not in the program itself.

## Tests

`cargo test` needs no AMT machine: `meshcmd` and `curl` are replaced by scripts with recorded answers.

License: MPL-2.0
