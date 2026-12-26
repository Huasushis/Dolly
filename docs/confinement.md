# What a module can do on your machine

Packages are programs, often written by somebody else. Dolly runs each module in
a closed environment. By default a module can receive and send messages, use its
own files, and nothing else. Everything beyond that is an entry in a
[deployment file](files.md#deployment-file) that you write.

- [What a module sees](#what-a-module-sees)
- [Giving a module more](#giving-a-module-more)
- [Limits](#limits)
- [Requirements](#requirements)
- [Without confinement](#without-confinement)
- [What this does not protect from](#what-this-does-not-protect-from)

## What a module sees

| Place | Contents | Writable |
|---|---|---|
| `/data` | The module's own files. Kept across restarts. Also the working directory and `HOME` | yes |
| `/tmp` | Temporary files. May be emptied | yes |
| `/package` | The files of its package | no |
| `/folders/ROLE` | Folders you gave it | if the package asks for it |
| `/usr`, `/bin`, `/lib`, parts of `/etc` | The operating system | no |

It does not see your home directory, other modules, other programs, or the
network. It has no rights of an administrator and cannot get any. System calls
that ordinary programs do not need, but attacks do, are refused. When its main
process ends, the kernel ends everything it has started.

## Giving a module more

A package says what it needs, by **role**, and `dolly package install` displays
it. A role is a name the author chooses, such as `photos`. The deployment file
says what the role stands for on your machine:

```json
{
  "format": 1,
  "services": {
    "api": {"kind": "remote", "protocol": "https", "host": "api.example.com", "port": 443, "timeout_ms": 10000}
  },
  "bindings": {"Album": {"api": "api"}},
  "folders": {"Album": {"photos": "/home/me/Pictures"}},
  "secrets": {"Album": {"token": "/home/me/.config/album-token"}},
  "listeners": {"Album": {"web": {"host": "127.0.0.1", "port": 8080}}}
}
```

| Entry | Effect |
|---|---|
| `services`, `bindings` | The module can connect to this address and to no other, see [network services](services.md) |
| `folders` | The folder appears inside as `/folders/ROLE`, read-only unless the package asks to write |
| `secrets` | The module can read the contents of this file. It must be readable only by you: `chmod 600`. Dolly does not store it. If the module prints it, or a line of it with at least six characters, the log and the status show `[secret ROLE]` instead |
| `listeners` | The module accepts connections at this address. `127.0.0.1` can only be reached from this machine. Port 0 lets the system choose |
| `network` | A list of modules that use the network like any other program of yours |

A new release of a package cannot take more than you gave the old one. If it
requires something new, it does not start until you add the entry.

Paths have to be written without symbolic links. A folder inside another one that
a different module may write to is refused, because that module could replace it
by a link. So are the directories in which Dolly keeps its own data.

**`network` is the widest of these entries.** A module that has it can reach
everything you can: the internet, other computers in your network, and services on
this machine that trust local connections. Prefer `services`. A package that must
have it says `"network": true` in its manifest and does not run without it.

## Limits

```json
{"format": 1, "limits": {"Album": {"memoryMb": 512, "processes": 20, "diskMb": 1000, "cpuPercent": 50}}}
```

| Limit | Meaning | When it is exceeded |
|---|---|---|
| `memoryMb` | Memory of all processes of the module | The module is ended and counts as failed |
| `processes` | Number of its processes | As above. If the kernel keeps the limit, starting another process fails instead |
| `diskMb` | Size of `/data` and `/tmp` | The module is ended |
| `cpuPercent` | Processor time. 100 is one processor | The module becomes slower |

The kernel keeps these limits if the instance was started by a manager that uses
systemd, and the system hands the necessary *controllers* to users. Otherwise
Dolly measures twice a second, so for a moment a module can use more. The size of
files is always measured. `cpuPercent` cannot be kept by measuring. Where it
cannot be enforced, the instance does not start.

## Requirements

- Linux on x86-64 or ARM64.
- [Bubblewrap](https://github.com/containers/bubblewrap), the program `bwrap` that
  Flatpak uses, too. It needs no special rights. Install it with `apt install
  bubblewrap`, `dnf install bubblewrap`, `pacman -S bubblewrap` or `zypper install
  bubblewrap`.
- Permission for ordinary users to create *user namespaces*. Most distributions
  allow it. Ubuntu since 23.10 restricts it. Either allow it for `bwrap` with an
  [AppArmor profile](https://documentation.ubuntu.com/security/security-features/privilege-restriction/apparmor/),
  or for all programs with
  `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`.

If something is missing, Dolly refuses to run modules and says why.

## Without confinement

```sh
dolly run my-instance --unconfined        # or DOLLY_UNCONFINED=1
```

Modules then run with all your rights, like any program you start yourself. Folders,
secrets and listeners work as before, but nothing keeps a module from using other
files or addresses. Do this only with packages that you would also run directly.

Inside a container you usually need this option, because containers may not create
further namespaces. The container is then the boundary, and all modules of the
instance share it. The image in this repository sets the option.

## What this does not protect from

- **Errors in the kernel.** All programs share it. Against an attacker who has such
  an error at hand, only a virtual machine helps.
- **What a module may do.** It can send the contents of a folder you gave it to a
  service you gave it.
- **Its messages.** A module decides what it sends, and the receivers decide whether
  they believe it.
- **Use of the machine** beyond the limits you set.

The [confinement checks](evidence.md#confinement) describe which rules are
tested with local files and servers, which are checked through process and
mount information, and which are evaluated in memory.
