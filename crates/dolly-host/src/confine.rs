//! Confinement of module processes.
//!
//! A module sees a file system that contains only the operating system, its
//! package, its own directories and the folders it was given, all but the last
//! two read-only. It has no network except a loopback interface of its own,
//! sees no processes but its own, and cannot use system calls that programs
//! do not need but attacks do. When its first process ends, the kernel ends
//! all others.
//!
//! The work is done by bubblewrap, the program that also confines Flatpak
//! applications. It needs no special rights. This file decides what to ask it
//! for, and prepares what it does not do: the filter for system calls, and
//! sockets inside the network of the module.

use crate::{HostError, Result, fail};
use dolly_config::deploy::Grants;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Places inside, the same for every module on every machine.
pub const PACKAGE: &str = "/package";
pub const DATA: &str = "/data";
pub const FOLDERS: &str = "/folders";
pub const SERVICES: &str = "/services";

/// Parts of `/etc` that programs need to start, to know the time zone and to
/// check certificates. Whatever does not exist is left out.
const SETTINGS: &[&str] = &[
    "ld.so.cache",
    "ld.so.conf",
    "ld.so.conf.d",
    "alternatives",
    "ssl",
    "pki",
    "ca-certificates",
    "ca-certificates.conf",
    "crypto-policies",
    "localtime",
    "mime.types",
];

/// How to install what is missing.
const HELP: &str = "Install the package \"bubblewrap\" and allow unprivileged user namespaces, see \
                    docs/confinement.md. To run modules with all your rights instead, use --unconfined";

pub struct View<'a> {
    /// The interpreter, or `None` if the package contains the program.
    pub interpreter: Option<&'a Path>,
    pub package: &'a Path,
    pub data: &'a Path,
    /// For temporary files; everything in it may be lost.
    pub cache: &'a Path,
    /// Directory with sockets for services, if there are any.
    pub services: Option<&'a Path>,
    pub grants: &'a Grants,
    /// Names of services and the loopback addresses that stand for them.
    pub hosts: &'a BTreeMap<String, std::net::IpAddr>,
    pub environment: &'a [(&'a str, OsString)],
}

/// The interpreter's directory tree, if it is not part of the system.
fn installation(interpreter: &Path) -> Result<Option<PathBuf>> {
    if interpreter.starts_with("/usr") || interpreter.starts_with("/bin") {
        return Ok(None);
    }
    // PREFIX/bin/python3
    let prefix = interpreter.parent().and_then(Path::parent);
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    match prefix.filter(|p| p.components().count() > 2 && !home.starts_with(p)) {
        Some(prefix) => Ok(Some(prefix.to_path_buf())),
        None => fail(format!(
            "{} is not in a directory of its own that a module could be given",
            interpreter.display()
        )),
    }
}

/// Arguments for bubblewrap, without those for descriptors.
pub fn arguments(view: &View) -> Result<Vec<OsString>> {
    let mut all: Vec<OsString> = Vec::new();
    let mut add = |parts: &[&OsStr]| all.extend(parts.iter().map(|p| p.to_os_string()));
    let s = OsStr::new;
    for option in [
        "--unshare-user",
        "--unshare-ipc",
        "--unshare-pid",
        "--unshare-uts",
        "--unshare-cgroup-try",
        "--die-with-parent",
        "--new-session",
    ] {
        add(&[s(option)]);
    }
    if !view.grants.network {
        add(&[s("--unshare-net")]);
    }
    add(&[s("--hostname"), s("module"), s("--ro-bind"), s("/usr"), s("/usr")]);
    for name in ["/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32"] {
        match std::fs::read_link(name) {
            Ok(target) => add(&[s("--symlink"), target.as_os_str(), s(name)]),
            Err(_) if Path::new(name).is_dir() => add(&[s("--ro-bind"), s(name), s(name)]),
            Err(_) => {}
        }
    }
    let mut settings: Vec<PathBuf> =
        SETTINGS.iter().map(|name| Path::new("/etc").join(name)).collect();
    settings.push("/var/lib/ca-certificates".into());
    if view.grants.network {
        settings.push("/etc/resolv.conf".into());
    }
    for path in &settings {
        // Some of these are links to places that are not visible inside.
        if let Ok(real) = path.canonicalize() {
            add(&[s("--ro-bind-try"), real.as_os_str(), path.as_os_str()]);
        }
    }
    if let Some(interpreter) = view.interpreter
        && let Some(prefix) = installation(interpreter)?
    {
        add(&[s("--ro-bind"), prefix.as_os_str(), prefix.as_os_str()]);
    }
    let (temporary, shared) = (view.cache.join("tmp"), view.cache.join("shm"));
    for directory in [&temporary, &shared] {
        std::fs::create_dir_all(directory)
            .map_err(|e| HostError(format!("{}: {e}", directory.display())))?;
    }
    add(&[s("--proc"), s("/proc"), s("--dev"), s("/dev")]);
    add(&[s("--bind"), shared.as_os_str(), s("/dev/shm")]);
    add(&[s("--bind"), temporary.as_os_str(), s("/tmp")]);
    add(&[s("--symlink"), s("/tmp"), s("/var/tmp")]);
    add(&[s("--ro-bind"), view.package.as_os_str(), s(PACKAGE)]);
    add(&[s("--bind"), view.data.as_os_str(), s(DATA)]);
    if let Some(directory) = view.services {
        add(&[s("--ro-bind"), directory.as_os_str(), s(SERVICES)]);
    }
    for (role, folder) in &view.grants.folders {
        let how = if folder.write { "--bind" } else { "--ro-bind" };
        let inside = Path::new(FOLDERS).join(role);
        add(&[s(how), folder.path.as_os_str(), inside.as_os_str()]);
    }
    add(&[s("--chdir"), s(DATA), s("--clearenv")]);
    for (name, value) in view.environment {
        add(&[s("--setenv"), s(name), value]);
    }
    Ok(all)
}

/// Small files that replace those of the system: they would reveal other
/// users and hosts, or lead to services that are not reachable.
pub fn replaced_settings(view: &View) -> Vec<(&'static str, String)> {
    let user = rustix::process::getuid().as_raw();
    let group = rustix::process::getgid().as_raw();
    let mut hosts = String::from("127.0.0.1 localhost\n::1 localhost\n");
    view.hosts.iter().for_each(|(name, ip)| hosts += &format!("{ip} {name}\n"));
    let names = if view.grants.network { "files dns" } else { "files" };
    let mut files = vec![
        ("/etc/passwd", format!("module:x:{user}:{group}::{DATA}:/bin/false\n")),
        ("/etc/group", format!("module:x:{group}:\n")),
        ("/etc/nsswitch.conf", format!("passwd: files\ngroup: files\nhosts: {names}\n")),
    ];
    if !view.grants.network || !view.hosts.is_empty() {
        files.push(("/etc/hosts", hosts));
    }
    files
}

/// Checks once, before anything starts, that confinement works here.
pub fn check() -> Result<PathBuf> {
    let Ok(program) = crate::process::find_program("bwrap") else {
        return fail(format!("modules cannot be confined: bubblewrap is not installed. {HELP}"));
    };
    let mut command = std::process::Command::new(&program);
    command.args(["--unshare-user", "--unshare-pid", "--unshare-net", "--ro-bind", "/", "/"]);
    command.args(["--proc", "/proc", "--dev", "/dev", "--die-with-parent", "true"]);
    let done = command
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| HostError(format!("cannot start {}: {e}", program.display())))?;
    if !done.status.success() {
        let reason = String::from_utf8_lossy(&done.stderr);
        return fail(format!("modules cannot be confined: {}. {HELP}", reason.trim()));
    }
    Ok(program)
}

// ----- system calls -----

#[cfg(target_arch = "x86_64")]
const ARCHITECTURE: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const ARCHITECTURE: u32 = 0xc000_00b7;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the filter for system calls has to be written for this processor first");

/// Not needed by ordinary programs. They change the machine, look into other
/// processes, or belong to parts of the kernel with a history of errors.
const REFUSED: &[libc::c_long] = &[
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_chroot,
    libc::SYS_open_tree,
    libc::SYS_move_mount,
    libc::SYS_fsopen,
    libc::SYS_fsconfig,
    libc::SYS_fsmount,
    libc::SYS_fspick,
    libc::SYS_mount_setattr,
    libc::SYS_unshare,
    libc::SYS_setns,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_kcmp,
    libc::SYS_pidfd_getfd,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_keyctl,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_open_by_handle_at,
    libc::SYS_kexec_load,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_reboot,
    libc::SYS_swapon,
    libc::SYS_swapoff,
    libc::SYS_syslog,
    libc::SYS_acct,
    libc::SYS_quotactl,
    libc::SYS_settimeofday,
    libc::SYS_clock_settime,
    libc::SYS_clock_adjtime,
    libc::SYS_adjtimex,
    libc::SYS_sethostname,
    libc::SYS_setdomainname,
    libc::SYS_vhangup,
];
/// Reported as absent, so that programs use the older way instead.
const ABSENT: &[libc::c_long] = &[
    // Its flags are in memory, where the filter cannot see them.
    libc::SYS_clone3,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
];

/// The filter as the kernel expects it: instructions of the classic Berkeley
/// Packet Filter, eight bytes each.
pub fn system_call_filter(network: bool) -> Vec<u8> {
    const LOAD: u16 = 0x20;
    const EQUAL: u16 = 0x15;
    const AT_LEAST: u16 = 0x35;
    const ANY_BIT: u16 = 0x45;
    const RETURN: u16 = 0x06;
    const ALLOW: u32 = 0x7fff_0000;
    const KILL: u32 = 0x8000_0000;
    // Offsets in `struct seccomp_data`: number, architecture, arguments.
    let argument = |n: u32| 16 + 8 * n;
    let error = |code: i32| 0x0005_0000 | code as u32;

    let mut program: Vec<(u16, u8, u8, u32)> = Vec::new();
    // Each test skips the following instruction unless it applies.
    program.extend([(LOAD, 0, 0, 4), (EQUAL, 1, 0, ARCHITECTURE), (RETURN, 0, 0, KILL)]);
    program.push((LOAD, 0, 0, 0));
    if cfg!(target_arch = "x86_64") {
        // Numbers of the x32 interface, which would bypass the list.
        program.extend([(AT_LEAST, 0, 1, 0x4000_0000), (RETURN, 0, 0, error(libc::ENOSYS))]);
    }
    for (list, code) in [(REFUSED, libc::EPERM), (ABSENT, libc::ENOSYS)] {
        for number in list {
            program.extend([(EQUAL, 0, 1, *number as u32), (RETURN, 0, 0, error(code))]);
        }
    }
    // No further namespaces, in which a process would have more rights.
    let namespaces = libc::CLONE_NEWUSER
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWCGROUP;
    program.extend([
        (EQUAL, 0, 4, libc::SYS_clone as u32),
        (LOAD, 0, 0, argument(0)),
        (ANY_BIT, 0, 1, namespaces as u32),
        (RETURN, 0, 0, error(libc::EPERM)),
        (RETURN, 0, 0, ALLOW),
    ]);
    // No typing into terminals.
    program.extend([
        (EQUAL, 0, 5, libc::SYS_ioctl as u32),
        (LOAD, 0, 0, argument(1)),
        (EQUAL, 1, 0, libc::TIOCSTI as u32),
        (EQUAL, 0, 1, libc::TIOCLINUX as u32),
        (RETURN, 0, 0, error(libc::EPERM)),
        (RETURN, 0, 0, ALLOW),
    ]);
    // Only common kinds of sockets. A module that shares the network of the
    // machine could reach other programs through abstract Unix sockets, such
    // as the desktop, so it gets none. Pairs of connected sockets still work.
    let mut families = vec![libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK];
    if !network {
        families.push(libc::AF_UNIX);
    }
    let count = families.len() as u8;
    program.push((EQUAL, 0, count + 2, libc::SYS_socket as u32));
    program.push((LOAD, 0, 0, argument(0)));
    for (i, family) in families.iter().enumerate() {
        program.push((EQUAL, count - i as u8, 0, *family as u32));
    }
    program.push((RETURN, 0, 0, error(libc::EAFNOSUPPORT)));
    program.push((RETURN, 0, 0, ALLOW));

    let encode = |(code, yes, no, k): (u16, u8, u8, u32)| {
        let mut bytes = [0u8; 8];
        bytes[..2].copy_from_slice(&code.to_ne_bytes());
        (bytes[2], bytes[3]) = (yes, no);
        bytes[4..].copy_from_slice(&k.to_ne_bytes());
        bytes
    };
    program.into_iter().flat_map(encode).collect()
}

// ----- sockets inside -----

const MAX_SOCKETS: usize = 32;

/// Opens listening sockets in the network of another process, which must be in
/// a user namespace that belongs to this user. The addresses need not exist
/// there yet.
pub fn listen_inside(process: i32, addresses: &[SocketAddr]) -> io::Result<Vec<TcpListener>> {
    assert!(addresses.len() <= MAX_SOCKETS, "limited by the number of services");
    if addresses.is_empty() {
        return Ok(Vec::new());
    }
    let network = OwnedFd::from(std::fs::File::open(format!("/proc/{process}/ns/net"))?);
    // The namespace of users that owns it: NS_GET_USERNS.
    // SAFETY: a plain request on a descriptor that is open.
    let users = unsafe { libc::ioctl(network.as_raw_fd(), 0xb701) };
    if users < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call returned a new descriptor.
    let users = unsafe { OwnedFd::from_raw_fd(users) };
    let kinds = (rustix::net::SocketFlags::CLOEXEC, rustix::net::SocketType::STREAM);
    let (here, there) =
        rustix::net::socketpair(rustix::net::AddressFamily::UNIX, kinds.1, kinds.0, None)?;
    // Only a process with one thread may enter a user namespace.
    // SAFETY: the child calls nothing but the system until it exits.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            let code = open_all(users.as_raw_fd(), network.as_raw_fd(), addresses, &there);
            // SAFETY: ends the child without running anything of the parent.
            unsafe { libc::_exit(code) }
        }
        child => {
            drop(there);
            let received = receive(&here, addresses.len());
            let mut status = 0;
            // SAFETY: waits for the child created above.
            while unsafe { libc::waitpid(child, &mut status, 0) } < 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
            match (received, libc::WEXITSTATUS(status)) {
                (Ok(sockets), 0) if sockets.len() == addresses.len() => Ok(sockets),
                (_, code) if code != 0 => Err(io::Error::from_raw_os_error(code)),
                (Err(e), _) => Err(e),
                _ => Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
    }
}

/// Runs in the child. Must not allocate or lock. Returns an error number or 0.
fn open_all(users: RawFd, network: RawFd, addresses: &[SocketAddr], to: &OwnedFd) -> i32 {
    use rustix::net::{self, AddressFamily, SocketType, sockopt};
    let run = || -> rustix::io::Result<()> {
        let check = |result: i32| match result {
            0 => Ok(()),
            // SAFETY: reads the error number of this thread.
            _ => Err(rustix::io::Errno::from_raw_os_error(unsafe { *libc::__errno_location() })),
        };
        // SAFETY: only changes which namespaces this process is in.
        check(unsafe { libc::setns(users, libc::CLONE_NEWUSER) })?;
        // SAFETY: as above.
        check(unsafe { libc::setns(network, libc::CLONE_NEWNET) })?;
        for address in addresses {
            let family = if address.is_ipv4() { AddressFamily::INET } else { AddressFamily::INET6 };
            let flags = net::SocketFlags::CLOEXEC;
            let socket = net::socket_with(family, SocketType::STREAM, flags, None)?;
            match address.is_ipv4() {
                true => sockopt::set_ip_freebind(&socket, true)?,
                false => {
                    let on: libc::c_int = 1;
                    // SAFETY: passes a pointer to an integer and its size.
                    check(unsafe {
                        libc::setsockopt(
                            socket.as_raw_fd(),
                            libc::IPPROTO_IPV6,
                            libc::IPV6_FREEBIND,
                            (&raw const on).cast(),
                            size_of::<libc::c_int>() as u32,
                        )
                    })?;
                }
            }
            net::bind(&socket, address)?;
            net::listen(&socket, 64)?;
            // One message each: the buffer for descriptors stays small.
            let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = net::SendAncillaryBuffer::new(&mut space);
            use std::os::fd::AsFd;
            let one = [socket.as_fd()];
            control.push(net::SendAncillaryMessage::ScmRights(&one));
            let byte = [io::IoSlice::new(b"s")];
            net::sendmsg(to, &byte, &mut control, net::SendFlags::empty())?;
        }
        Ok(())
    };
    run().map_or_else(|e| e.raw_os_error(), |()| 0)
}

fn receive(from: &OwnedFd, count: usize) -> io::Result<Vec<TcpListener>> {
    use rustix::net;
    let mut sockets = Vec::new();
    while sockets.len() < count {
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = net::RecvAncillaryBuffer::new(&mut space);
        let mut byte = [0u8; 1];
        let mut buffer = [io::IoSliceMut::new(&mut byte)];
        let flags = net::RecvFlags::CMSG_CLOEXEC;
        let got = net::recvmsg(from, &mut buffer, &mut control, flags)?;
        for message in control.drain() {
            if let net::RecvAncillaryMessage::ScmRights(descriptors) = message {
                sockets.extend(descriptors.map(TcpListener::from));
            }
        }
        if got.bytes == 0 {
            break; // the child reports the reason when it exits
        }
    }
    Ok(sockets)
}

/// Joins arguments the way `--args` expects them.
pub fn joined(arguments: &[OsString]) -> Vec<u8> {
    arguments.iter().flat_map(|a| a.as_bytes().iter().copied().chain([0])).collect()
}

/// Lets a descriptor survive the start of another program.
pub fn keep_open(descriptor: RawFd) -> io::Result<()> {
    // SAFETY: the caller owns the descriptor and keeps it open meanwhile.
    let borrowed = unsafe { BorrowedFd::borrow_raw(descriptor) };
    Ok(rustix::io::fcntl_setfd(borrowed, rustix::io::FdFlags::empty())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Evaluate only the instructions generated by system_call_filter. The
    /// inputs are numbers in memory. Nothing is submitted to the kernel.
    fn decision(network: bool, number: libc::c_long, first: u32, second: u32) -> u32 {
        let data = [number as u32, ARCHITECTURE, 0, 0, first, 0, second, 0];
        let filter = system_call_filter(network);
        let mut register = 0;
        let (instructions, rest) = filter.as_chunks::<8>();
        assert!(rest.is_empty());
        let mut instructions = instructions.iter();
        while let Some(bytes) = instructions.next() {
            let operation = u16::from_ne_bytes([bytes[0], bytes[1]]);
            let value = u32::from_ne_bytes(bytes[4..].try_into().unwrap());
            let take = match operation {
                0x20 => {
                    register = data[value as usize / 4];
                    continue;
                }
                0x15 => register == value,
                0x35 => register >= value,
                0x45 => register & value != 0,
                0x06 => return value,
                _ => panic!("unknown filter instruction"),
            };
            let skip = bytes[if take { 2 } else { 3 }];
            for _ in 0..skip {
                instructions.next().expect("jump outside the filter");
            }
        }
        panic!("the filter did not return a decision");
    }

    #[test]
    fn filter_refuses_privileged_operations_in_both_network_modes() {
        let refused = 0x0005_0000 | libc::EPERM as u32;
        let absent = 0x0005_0000 | libc::ENOSYS as u32;
        let unsupported = 0x0005_0000 | libc::EAFNOSUPPORT as u32;
        let allowed = 0x7fff_0000;
        for network in [false, true] {
            let check = |number, first, second| decision(network, number, first, second);
            for number in [
                libc::SYS_unshare,
                libc::SYS_mount,
                libc::SYS_ptrace,
                libc::SYS_bpf,
                libc::SYS_keyctl,
            ] {
                assert_eq!(check(number, 0, 0), refused);
            }
            for number in [libc::SYS_clone3, libc::SYS_io_uring_setup] {
                assert_eq!(check(number, 0, 0), absent);
            }
            #[cfg(target_arch = "x86_64")]
            assert_eq!(check(0x4000_0000 + libc::SYS_getpid, 0, 0), absent);
            assert_eq!(check(libc::SYS_clone, libc::CLONE_NEWUSER as u32, 0), refused);
            assert_eq!(check(libc::SYS_clone, 0, 0), allowed);
            assert_eq!(check(libc::SYS_ioctl, 0, libc::TIOCSTI as u32), refused);
            assert_eq!(check(libc::SYS_ioctl, 0, libc::TIOCLINUX as u32), refused);
            assert_eq!(check(libc::SYS_socket, libc::AF_VSOCK as u32, 0), unsupported);
            assert_eq!(check(libc::SYS_socket, libc::AF_INET as u32, 0), allowed);
            assert_eq!(
                check(libc::SYS_socket, libc::AF_UNIX as u32, 0),
                if network { unsupported } else { allowed }
            );
        }
    }
}
