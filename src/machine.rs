use crate::context::{self, Address, Client, Endpoint, Remote};
use crate::dns_forward::{forward_tcp, forward_udp};
use crate::menubar::{self, MenuBar, Status};
use crate::polled::PolledStream;
use crate::tty::{is_tty, RawMode};
use crate::vmflow;
use crate::vmmemory::{self, Allowance};
use crate::vmproto::{self, ExecRequest, Frame, Tunnel};
use anyhow::{anyhow, bail, Context, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_foundation::{NSArray, NSString, NSURL};
use objc2_virtualization::*;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const DEFAULT_MEMORY_MIB: u64 = 2048;
const DATA_DISK_BYTES: u64 = 100 << 30;
const START_TIMEOUT: Duration = Duration::from_secs(60);
const POWEROFF_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_BEFORE_RESTART: Duration = Duration::from_secs(60);

struct Paths {
    home: PathBuf,
    state: PathBuf,
    vm_image: PathBuf,
    run_sock: PathBuf,
    docker_sock: PathBuf,
}

impl Paths {
    fn new() -> Result<Paths> {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?);
        let base = home.join(".fast-docker");
        Ok(Paths { state: base.join("machine"), vm_image: base.join("vm"), run_sock: base.join("run.sock"), docker_sock: base.join("docker.sock"), home })
    }
    fn file(&self, name: &str) -> PathBuf {
        self.state.join(name)
    }
}

fn share_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let dir = exe.parent().unwrap_or(Path::new("/"));
    for candidate in [dir.join("vm"), dir.join("../share/fast-docker")] {
        if candidate.join("guest").exists() && candidate.join("vm-assets.sh").exists() {
            return Ok(candidate);
        }
    }
    bail!("Linux guest not found next to {} (expected vm/guest and vm/vm-assets.sh, or ../share/fast-docker); build it with make", exe.display())
}

fn prepare_vm_image(share: &Path, image: &Path) -> Result<()> {
    let (guest, script) = (share.join("guest"), share.join("vm-assets.sh"));
    let mut hasher = DefaultHasher::new();
    for source in [&guest, &script] {
        hasher.write(&fs::read(source).with_context(|| format!("read {}", source.display()))?);
    }
    let sources = format!("{:016x}", hasher.finish());
    let built_from = image.join("built-from");
    if fs::read_to_string(&built_from).is_ok_and(|built| built == sources) {
        return Ok(());
    }
    if is_tty(2) {
        eprintln!("Downloading the Linux kernel and packages from Alpine Linux to build the VM image...");
    }
    fs::create_dir_all(image).with_context(|| format!("create {}", image.display()))?;
    if built_from.exists() {
        fs::remove_file(&built_from)?;
    }
    let out = Command::new("/bin/sh")
        .args([&script, image, &guest])
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {}", script.display()))?;
    if !out.status.success() {
        bail!(
            "building the Linux VM image failed with {}; it needs access to dl-cdn.alpinelinux.org, or to the mirror in ALPINE_MIRROR\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    fs::write(&built_from, sources).with_context(|| format!("write {}", built_from.display()))
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some("__vmhost") => vmhost_main(&args[2..]),
        Some(menubar::COMMAND) => menubar::main(),
        Some("machine") => machine_cmd(&args[2..]),
        _ => return run(&args[1..]),
    };
    finish(result)
}

fn finish(result: Result<i32>) -> i32 {
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {:#}", e);
            1
        }
    }
}

const MACHINE_USAGE: &str = "Manage the Linux VM on macOS

Usage: fast-docker machine COMMAND

Commands:
  status    Check if the machine is running
  start     Start the VM [--cpus N] [--memory MiB]
  stop      Shut down and keep the data disk
  rm        Delete the machine and its data disk

Run 'fast-docker machine COMMAND --help' for details.";

enum MachineCommand {
    Help(&'static str),
    Start { cpus: usize, memory: u64 },
    Stop,
    Status,
    Remove { force: bool },
}

fn parse_machine(args: &[String]) -> Result<MachineCommand> {
    use MachineCommand::*;
    let Some((command, flags)) = args.split_first() else {
        return Ok(Help(MACHINE_USAGE));
    };
    let usage = match command.as_str() {
        "-h" | "--help" => return Ok(Help(MACHINE_USAGE)),
        "start" => "Start the Linux VM on macOS

Usage: fast-docker machine start [OPTIONS]

Options:
  --cpus N      CPU count (default: up to 4)
  --memory MiB  Memory in MiB (default: 2048)

Stop the machine before changing these settings.
Example:
  fast-docker machine start --cpus 2 --memory 4096",
        "stop" => "Shut down the VM and keep its data disk

Usage: fast-docker machine stop",
        "status" => "Print running or stopped without starting the VM

Usage: fast-docker machine status",
        "rm" => "Delete the stopped VM and its data disk
All VM images, containers and volumes will be lost.

Usage: fast-docker machine rm [OPTIONS]

Options:
  -f, --force  Skip the confirmation prompt",
        _ => bail!("Unknown machine command.\n\n{MACHINE_USAGE}"),
    };
    if flags.iter().any(|arg| matches!(arg.as_str(), "-h" | "--help")) {
        return Ok(Help(usage));
    }
    match command.as_str() {
        "start" => {
            let (cpus, memory) = start_flags(flags)
                .map_err(|e| anyhow!("{e}\n\nRun 'fast-docker machine start --help' for examples."))?;
            Ok(Start { cpus, memory })
        }
        "stop" if flags.is_empty() => Ok(Stop),
        "status" if flags.is_empty() => Ok(Status),
        "rm" if flags.iter().all(|arg| matches!(arg.as_str(), "-f" | "--force")) => {
            Ok(Remove { force: !flags.is_empty() })
        }
        _ => bail!("Unexpected argument.\n\n{usage}"),
    }
}

fn machine_cmd(args: &[String]) -> Result<i32> {
    use MachineCommand::*;
    match parse_machine(args)? {
        Help(usage) => {
            println!("{usage}");
            Ok(0)
        }
        Start { cpus, memory } => {
            let paths = Paths::new()?;
            if running(&paths) {
                println!("fast-docker machine is already running");
                return Ok(0);
            }
            if is_tty(2) {
                eprintln!("Starting machine ({cpus} CPUs, {memory} MiB)...");
            }
            start(&paths, cpus, memory)?;
            println!("fast-docker machine started; Docker API at unix://{}", paths.docker_sock.display());
            Ok(0)
        }
        Stop => {
            stop(&Paths::new()?)?;
            Ok(0)
        }
        Status => {
            println!("{}", if running(&Paths::new()?) { "running" } else { "stopped" });
            Ok(0)
        }
        Remove { force } => {
            let paths = Paths::new()?;
            let require_stopped = || {
                if running(&paths) {
                    bail!("Machine is running. Stop it first with:\n  fast-docker machine stop");
                }
                Ok(())
            };
            require_stopped()?;
            if !force {
                eprintln!("This permanently deletes all images, containers\nand volumes in the fast-docker VM.");
                eprint!("Delete the machine and its data disk? [y/N] ");
                let mut answer = String::new();
                if io::stdin().read_line(&mut answer)? == 0 || !is_tty(0) {
                    eprintln!();
                }
                if !answer.trim().eq_ignore_ascii_case("y") {
                    eprintln!("Cancelled. No data was deleted.");
                    return Ok(1);
                }
                require_stopped()?;
            }
            if paths.state.exists() {
                fs::remove_dir_all(&paths.state).with_context(|| format!("remove {}", paths.state.display()))?;
                if is_tty(2) {
                    eprintln!("Machine and data disk removed.");
                }
            } else if is_tty(2) {
                eprintln!("No machine data to remove.");
            }
            Ok(0)
        }
    }
}

fn start_flags(args: &[String]) -> Result<(usize, u64)> {
    let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    let (mut cpus, mut memory) = (ncpu.min(4), DEFAULT_MEMORY_MIB);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned()).ok_or_else(|| anyhow!("flag needs an argument: {}", flag));
        match flag {
            "--cpus" => {
                cpus = value()?.parse().ok().filter(|&n| n > 0)
                    .context("--cpus needs a positive integer, e.g. --cpus 2")?;
            }
            "--memory" => {
                memory = value()?.parse().ok().filter(|&n| n > 0 && n <= u64::MAX >> 20)
                    .context("--memory needs a positive MiB count, e.g. --memory 2048")?;
            }
            _ => bail!("unknown flag: {}", flag),
        }
    }
    Ok((cpus, memory))
}

fn running(paths: &Paths) -> bool {
    UnixStream::connect(&paths.docker_sock).is_ok()
}

fn read_pid(paths: &Paths) -> Option<i32> {
    fs::read_to_string(paths.file("vmhost.pid")).ok()?.trim().parse().ok()
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn tail(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn start(paths: &Paths, cpus: usize, memory: u64) -> Result<()> {
    let share = share_dir()?;
    fs::create_dir_all(&paths.state).with_context(|| format!("create {}", paths.state.display()))?;
    let lock = fs::File::create(paths.file("start.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        bail!("lock {}: {}", paths.file("start.lock").display(), io::Error::last_os_error());
    }
    if running(paths) {
        return Ok(());
    }
    if let Some(pid) = read_pid(paths) {
        if alive(pid) {
            bail!("fast-docker machine host process {} is running but not answering; see {}", pid, paths.file("host.log").display());
        }
    }
    prepare_vm_image(&share, &paths.vm_image)?;
    let disk = paths.file("data.img");
    if !disk.exists() {
        let f = fs::File::create(&disk).with_context(|| format!("create {}", disk.display()))?;
        f.set_len(DATA_DISK_BYTES)?;
    }
    let log = fs::OpenOptions::new().create(true).append(true).open(paths.file("host.log"))?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["__vmhost", "--cpus", &cpus.to_string(), "--memory", &memory.to_string()])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("start the fast-docker machine host process")?;
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if running(paths) {
            return Ok(());
        }
        if let Some(st) = child.try_wait()? {
            bail!(
                "fast-docker machine host exited with {}\n{}\nconsole:\n{}",
                st,
                tail(&paths.file("host.log"), 20),
                tail(&paths.file("console.log"), 20)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("fast-docker machine did not become ready within {:?}\nconsole:\n{}", START_TIMEOUT, tail(&paths.file("console.log"), 20))
}

fn stop(paths: &Paths) -> Result<()> {
    if let Ok(mut s) = UnixStream::connect(&paths.run_sock).map(PolledStream::from) {
        let req = ExecRequest { args: vec![vmproto::POWEROFF.to_string()], ..Default::default() };
        writeln!(s, "{}", serde_json::to_string(&req)?)?;
        let _ = io::copy(&mut s, &mut io::sink());
    }
    if let Some(pid) = read_pid(paths) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if alive(pid) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
    let _ = fs::remove_file(&paths.run_sock);
    let _ = fs::remove_file(&paths.docker_sock);
    let _ = fs::remove_file(paths.file("vmhost.pid"));
    Ok(())
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);
static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::SeqCst);
    if sig == libc::SIGWINCH {
        WINCH.store(true, Ordering::SeqCst);
    }
    let b = sig as u8;
    unsafe { libc::write(fd, &b as *const u8 as *const libc::c_void, 1) };
}

fn winsize() -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) };
    (ws.ws_row, ws.ws_col)
}

fn run(args: &[String]) -> i32 {
    let paths = match Paths::new() {
        Ok(p) => p,
        Err(e) => return finish(Err(e)),
    };
    let selected = context::take_selection(args).and_then(|(selection, rest)| {
        if let Some(dir) = selection.config.clone().or_else(|| context::process_env(context::CONFIG_DIR_ENV)) {
            std::env::set_var(context::CONFIG_DIR_ENV, without_links(&std::path::absolute(dir)?));
        }
        let client = Client::from_env(paths.docker_sock.clone());
        if rest.first().is_some_and(|a| a == "context") {
            return Ok(Err(client.command(&selection, &rest[1..])?));
        }
        let endpoint = if context::needs_engine(&rest) { client.resolve(&selection)? } else { Endpoint { context: client.current(&selection)?, remote: None } };
        Ok(Ok((endpoint, rest)))
    });
    match selected {
        Ok(Ok((endpoint, rest))) => finish(forward(&paths, endpoint, rest)),
        Ok(Err(code)) => code,
        Err(e) => {
            eprintln!("{e:#}");
            context::exit_code(&e)
        }
    }
}

fn without_links(path: &Path) -> PathBuf {
    match (path.canonicalize(), path.parent(), path.file_name()) {
        (Ok(real), _, _) => real,
        (Err(_), Some(parent), Some(name)) => without_links(parent).join(name),
        _ => path.to_path_buf(),
    }
}

fn tunnel(run_sock: &Path, address: &Address, key: String) -> Result<()> {
    let engine = context::dial(address);
    let error = engine.as_ref().err().map(|e| context::dial_error(address, e));
    let mut guest = UnixStream::connect(run_sock).with_context(|| format!("connect {}", run_sock.display()))?;
    let req = ExecRequest { tunnel: Some(Tunnel { key, error }), ..Default::default() };
    writeln!(guest, "{}", serde_json::to_string(&req)?)?;
    if let Ok(engine) = engine {
        splice(guest, engine)?;
    }
    Ok(())
}

fn forward(paths: &Paths, endpoint: Endpoint, mut args: Vec<String>) -> Result<i32> {
    if !running(paths) {
        let (cpus, memory) = start_flags(&[])?;
        start(paths, cpus, memory)?;
    }
    let address = endpoint.remote.as_ref().map(|r: &Remote| r.address.clone());
    if address.is_some() {
        args.insert(0, vmproto::ENDPOINT_COMMAND.into());
    }
    let tty = is_tty(0) && is_tty(1);
    let (rows, cols) = if tty { winsize() } else { (0, 0) };
    let (client_only_env, env): (BTreeMap<_, _>, BTreeMap<_, _>) = std::env::vars().partition(|(k, _)| vmproto::CLIENT_ONLY_ENV.contains(&k.as_str()));
    let env = env.into_iter().map(|(k, v)| format!("{}={}", k, v)).collect();
    let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
    let req = ExecRequest { args, tty, cwd, env, client_only_env, rows, cols, endpoint: Some(endpoint), tunnel: None };
    let mut conn = PolledStream::from(UnixStream::connect(&paths.run_sock).with_context(|| format!("connect {}", paths.run_sock.display()))?);
    writeln!(conn, "{}", serde_json::to_string(&req)?)?;
    let sender = Arc::new(Mutex::new(conn.try_clone()?));

    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        bail!("pipe: {}", io::Error::last_os_error());
    }
    SIGNAL_PIPE.store(fds[1], Ordering::SeqCst);
    let forwarded: &[libc::c_int] = if tty { &[libc::SIGWINCH] } else { &[libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] };
    for &s in forwarded {
        unsafe { libc::signal(s, on_signal as *const () as libc::sighandler_t) };
    }
    let sig_sender = sender.clone();
    let sig_read = fds[0];
    std::thread::spawn(move || {
        let mut f = unsafe { fs::File::from_raw_fd(sig_read) };
        let mut b = [0u8; 1];
        while f.read_exact(&mut b).is_ok() {
            let frame = if WINCH.swap(false, Ordering::SeqCst) {
                let (r, c) = winsize();
                Frame::Resize(r, c)
            } else {
                Frame::Signal(b[0] as i32)
            };
            if vmproto::write_frame(&mut *sig_sender.lock().unwrap(), &frame).is_err() {
                return;
            }
        }
    });

    let raw = if tty { RawMode::enable(0) } else { None };
    let in_sender = sender.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 32 * 1024];
        let mut stdin = io::stdin().lock();
        loop {
            match stdin.read(&mut buf) {
                Ok(n) if n > 0 => {
                    if vmproto::write_frame(&mut *in_sender.lock().unwrap(), &Frame::Stdin(buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
                _ => {
                    let _ = vmproto::write_frame(&mut *in_sender.lock().unwrap(), &Frame::StdinEof);
                    return;
                }
            }
        }
    });

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr();
    let code = loop {
        match vmproto::read_frame(&mut conn)? {
            Some(Frame::Stdout(b)) => {
                stdout.write_all(&b)?;
                stdout.flush()?;
            }
            Some(Frame::Stderr(b)) => stderr.write_all(&b)?,
            Some(Frame::Exit(c)) => {
                let _ = io::copy(&mut conn, &mut io::sink());
                break c;
            }
            Some(Frame::Dial(key)) => {
                let Some(address) = address.clone() else { continue };
                let run_sock = paths.run_sock.clone();
                std::thread::spawn(move || {
                    if let Err(e) = tunnel(&run_sock, &address, key) {
                        eprintln!("connect to {address}: {e:#}");
                    }
                });
            }
            Some(_) => {}
            None => break 255,
        }
    };
    drop(raw);
    Ok(code)
}

struct Vm {
    vm: Retained<VZVirtualMachine>,
}

unsafe impl Send for Vm {}
unsafe impl Sync for Vm {}

struct Host {
    queue: DispatchRetained<DispatchQueue>,
    vm: Arc<Vm>,
    allowance: Mutex<Allowance>,
}

struct Machine {
    host: RwLock<Arc<Host>>,
    clients: AtomicUsize,
    last_used: Mutex<Instant>,
}

struct ConnectedClient(Arc<Machine>);

impl Drop for ConnectedClient {
    fn drop(&mut self) {
        *self.0.last_used.lock().unwrap() = Instant::now();
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Machine {
    fn host(&self) -> Arc<Host> {
        self.host.read().unwrap().clone()
    }

    fn client(self: &Arc<Self>) -> ConnectedClient {
        self.clients.fetch_add(1, Ordering::SeqCst);
        ConnectedClient(self.clone())
    }

    fn unused_for(&self, time: Duration) -> bool {
        self.clients.load(Ordering::SeqCst) == 0 && self.last_used.lock().unwrap().elapsed() >= time
    }

    fn restart_if_idle(&self, boot: impl FnOnce() -> Result<Arc<Host>>) -> Result<()> {
        let mut host = self.host.write().unwrap();
        let powering_off = self.unused_for(IDLE_BEFORE_RESTART) && host.power_off_if_idle().unwrap_or_else(|e| {
            eprintln!("asking the virtual machine to restart: {e:#}");
            false
        });
        if powering_off {
            host.wait_stopped()?;
            *host = boot()?;
        }
        *self.last_used.lock().unwrap() = Instant::now();
        Ok(())
    }
}

fn url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.display().to_string()))
}

fn ns_err(e: &objc2_foundation::NSError) -> anyhow::Error {
    anyhow!("{}", e.localizedDescription())
}

fn host_nameservers(resolv_conf: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for ns in resolv_conf.lines().filter_map(|l| l.strip_prefix("nameserver")).map(str::trim) {
        for server in (ns, 53).to_socket_addrs().into_iter().flatten() {
            let server = match server.ip().to_canonical() {
                ip if ip.is_ipv4() => SocketAddr::new(ip, 53),
                _ => server,
            };
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
    }
    servers
}

fn answer_dns(mut guest: PolledStream) -> Result<()> {
    let mut transport = [0u8; 1];
    guest.read_exact(&mut transport)?;
    let query = vmproto::read_message(&mut guest)?;
    let servers = host_nameservers(&fs::read_to_string("/etc/resolv.conf").context("read /etc/resolv.conf")?);
    let answer = match transport[0] {
        vmproto::DNS_OVER_UDP => forward_udp(&query, &servers),
        vmproto::DNS_OVER_TCP => forward_tcp(&query, &servers),
        other => bail!("unknown transport {other}"),
    };
    let answer = answer.ok_or_else(|| anyhow!("no answer from {servers:?}"))?;
    Ok(vmproto::write_message(&mut guest, &answer)?)
}

fn connect_localhost(mut guest: PolledStream) -> Result<()> {
    let port: u16 = vmproto::read_line(&mut guest)?.trim().parse().context("port")?;
    let server = TcpStream::connect(("localhost", port)).with_context(|| format!("connect localhost:{port}"))?;
    Ok(splice(guest, unsafe { UnixStream::from_raw_fd(server.into_raw_fd()) })?)
}

type GuestHandler = fn(PolledStream) -> Result<()>;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[ivars = (&'static str, GuestHandler)]
    struct GuestConnections;

    unsafe impl NSObjectProtocol for GuestConnections {}

    unsafe impl VZVirtioSocketListenerDelegate for GuestConnections {
        #[unsafe(method(listener:shouldAcceptNewConnection:fromSocketDevice:))]
        fn accept(&self, _listener: &VZVirtioSocketListener, connection: &VZVirtioSocketConnection, _device: &VZVirtioSocketDevice) -> bool {
            let (what, handle) = *self.ivars();
            let fd = unsafe { libc::fcntl(connection.fileDescriptor(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd < 0 {
                eprintln!("{what}: {}", io::Error::last_os_error());
            } else {
                let guest = unsafe { UnixStream::from_raw_fd(fd) };
                std::thread::spawn(move || {
                    if let Err(e) = vmflow::controlled(guest).map_err(Into::into).and_then(|guest| handle(guest.into())) {
                        eprintln!("{what}: {e:#}");
                    }
                });
            }
            fd >= 0
        }
    }
);

impl GuestConnections {
    fn new(what: &'static str, handle: GuestHandler) -> Retained<Self> {
        let this = Self::alloc().set_ivars((what, handle));
        unsafe { msg_send![super(this), init] }
    }
}

fn configure(paths: &Paths, cpus: usize, memory_mib: u64) -> Result<Retained<VZVirtualMachineConfiguration>> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let cmdline = format!("console=hvc0 rdinit=/init quiet init_on_alloc=0 fast-docker.home={} fast-docker.time={}", paths.home.display(), now);
    unsafe {
        let boot = VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &url(&paths.vm_image.join("Image")));
        boot.setInitialRamdiskURL(Some(&url(&paths.vm_image.join("initrd.gz"))));
        boot.setCommandLine(&NSString::from_str(&cmdline));

        let config = VZVirtualMachineConfiguration::new();
        config.setBootLoader(Some(&boot));
        config.setCPUCount(cpus);
        config.setMemorySize(memory_mib << 20);

        let console = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        let console_log = VZFileSerialPortAttachment::initWithURL_append_error(VZFileSerialPortAttachment::alloc(), &url(&paths.file("console.log")), false).map_err(|e| ns_err(&e))?;
        console.setAttachment(Some(&console_log));
        config.setSerialPorts(&NSArray::from_retained_slice(&[Retained::into_super(console)]));

        let disk = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(VZDiskImageStorageDeviceAttachment::alloc(), &url(&paths.file("data.img")), false).map_err(|e| ns_err(&e))?;
        let block = VZVirtioBlockDeviceConfiguration::initWithAttachment(VZVirtioBlockDeviceConfiguration::alloc(), &disk);
        config.setStorageDevices(&NSArray::from_retained_slice(&[Retained::into_super(block)]));

        let net = VZVirtioNetworkDeviceConfiguration::new();
        net.setAttachment(Some(&VZNATNetworkDeviceAttachment::new()));
        config.setNetworkDevices(&NSArray::from_retained_slice(&[Retained::into_super(net)]));

        config.setSocketDevices(&NSArray::from_retained_slice(&[Retained::into_super(VZVirtioSocketDeviceConfiguration::new())]));
        config.setEntropyDevices(&NSArray::from_retained_slice(&[Retained::into_super(VZVirtioEntropyDeviceConfiguration::new())]));

        config.setMemoryBalloonDevices(&NSArray::from_retained_slice(&[Retained::into_super(VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new())]));

        let shares = vmproto::HOST_SHARES.map(|(tag, path)| (tag, Path::new(path))).into_iter().chain([("home", paths.home.as_path())]);
        let devices: Vec<_> = shares
            .map(|(tag, path)| {
                let shared = VZSharedDirectory::initWithURL_readOnly(VZSharedDirectory::alloc(), &url(path), false);
                let share = VZSingleDirectoryShare::initWithDirectory(VZSingleDirectoryShare::alloc(), &shared);
                let device = VZVirtioFileSystemDeviceConfiguration::initWithTag(VZVirtioFileSystemDeviceConfiguration::alloc(), &NSString::from_str(tag));
                device.setShare(Some(&share));
                Retained::into_super(device)
            })
            .collect();
        config.setDirectorySharingDevices(&NSArray::from_retained_slice(&devices));

        config.validateWithError().map_err(|e| ns_err(&e))?;
        Ok(config)
    }
}

impl Host {
    fn boot(config: &VZVirtualMachineConfiguration, memory: u64) -> Result<Host> {
        let queue = DispatchQueue::new("fast-docker.vm", None);
        let vm = unsafe { VZVirtualMachine::initWithConfiguration_queue(VZVirtualMachine::alloc(), config, &queue) };
        let host = Host { queue, vm: Arc::new(Vm { vm }), allowance: Mutex::new(Allowance::new(memory)) };
        let (tx, rx) = mpsc::channel::<Result<()>>();
        let vm = host.vm.clone();
        host.queue.exec_async(move || {
            let block = RcBlock::new(move |err: *mut objc2_foundation::NSError| {
                let r = if err.is_null() { Ok(()) } else { Err(ns_err(unsafe { &*err })) };
                let _ = tx.send(r);
            });
            unsafe { vm.vm.startWithCompletionHandler(&block) };
        });
        host.listen(vmproto::HOST_CONNECT_PORT, "connection to host.docker.internal", connect_localhost);
        host.listen(vmproto::HOST_DNS_PORT, "DNS query", answer_dns);
        rx.recv_timeout(Duration::from_secs(30)).map_err(|_| anyhow!("virtual machine start timed out"))??;
        Ok(host)
    }

    fn listen(&self, port: u32, what: &'static str, handle: GuestHandler) {
        let vm = self.vm.clone();
        self.queue.exec_async(move || unsafe {
            let device: Retained<VZVirtioSocketDevice> = Retained::cast_unchecked(vm.vm.socketDevices().firstObject().expect("configure adds a vsock device"));
            let delegate = GuestConnections::new(what, handle);
            let listener = VZVirtioSocketListener::new();
            listener.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            device.setSocketListener_forPort(&listener, port);
            std::mem::forget(delegate);
        });
    }

    fn set_memory_target(&self, bytes: u64) {
        let vm = self.vm.clone();
        self.queue.exec_async(move || unsafe {
            let balloon: Retained<VZVirtioTraditionalMemoryBalloonDevice> = Retained::cast_unchecked(vm.vm.memoryBalloonDevices().firstObject().expect("configure adds a memory balloon"));
            balloon.setTargetVirtualMachineMemorySize(bytes);
        });
    }

    fn fit_memory(&self) {
        while !self.stopped() {
            if let Err(e) = self.follow_guest_memory() {
                if self.stopped() {
                    return;
                }
                eprintln!("fitting the memory of the virtual machine: {e:#}");
                self.set_memory_target(self.allowance.lock().unwrap().grant_everything());
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn follow_guest_memory(&self) -> Result<()> {
        let conn = self.connect(vmproto::MEMORY_PORT)?;
        let mut guest = vmmemory::Guest::new(conn.try_clone()?, conn);
        loop {
            if let Some(target) = guest.next_target(&self.allowance)? {
                self.set_memory_target(target);
            }
            std::thread::sleep(vmmemory::SAMPLE_INTERVAL);
        }
    }

    fn power_off_if_idle(&self) -> Result<bool> {
        let mut conn = self.connect(vmproto::EXEC_PORT)?;
        let req = ExecRequest { args: vec![vmproto::POWEROFF_IF_IDLE.to_string()], ..Default::default() };
        writeln!(conn, "{}", serde_json::to_string(&req)?)?;
        let mut reply = String::new();
        BufReader::new(conn).read_line(&mut reply)?;
        Ok(reply.trim_end() == vmproto::POWERING_OFF)
    }

    fn wait_stopped(&self) -> Result<()> {
        let deadline = Instant::now() + POWEROFF_TIMEOUT;
        while !self.stopped() {
            if Instant::now() >= deadline {
                bail!("the virtual machine did not power off within {POWEROFF_TIMEOUT:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn stopped(&self) -> bool {
        let (tx, rx) = mpsc::channel();
        let vm = self.vm.clone();
        self.queue.exec_async(move || {
            let st = unsafe { vm.vm.state() };
            let _ = tx.send(st == VZVirtualMachineState::Stopped || st == VZVirtualMachineState::Error);
        });
        rx.recv().unwrap_or(true)
    }

    fn connect(&self, port: u32) -> io::Result<PolledStream> {
        let (tx, rx) = mpsc::channel::<io::Result<RawFd>>();
        let vm = self.vm.clone();
        self.queue.exec_async(move || unsafe {
            let devices = vm.vm.socketDevices();
            let Some(dev) = devices.firstObject() else {
                let _ = tx.send(Err(io::Error::other("no vsock device")));
                return;
            };
            let dev: Retained<VZVirtioSocketDevice> = Retained::cast_unchecked(dev);
            let block = RcBlock::new(move |conn: *mut VZVirtioSocketConnection, err: *mut objc2_foundation::NSError| {
                let r = if conn.is_null() {
                    let msg = if err.is_null() { "vsock connect failed".to_string() } else { (*err).localizedDescription().to_string() };
                    Err(io::Error::new(io::ErrorKind::ConnectionRefused, msg))
                } else {
                    let fd = libc::dup((*conn).fileDescriptor());
                    if fd < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(fd)
                    }
                };
                let _ = tx.send(r);
            });
            dev.connectToPort_completionHandler(port, &block);
        });
        let fd = rx.recv_timeout(Duration::from_secs(10)).map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "vsock connect timed out"))??;
        vmflow::controlled(unsafe { UnixStream::from_raw_fd(fd) }).map(PolledStream::from)
    }
}

fn copy_close(mut from: PolledStream, mut to: impl Write + AsRawFd) {
    let _ = io::copy(&mut from, &mut to);
    unsafe { libc::shutdown(to.as_raw_fd(), libc::SHUT_WR) };
}

fn splice(a: impl Into<PolledStream>, b: impl Into<PolledStream>) -> io::Result<()> {
    let (a, b) = (a.into(), b.into());
    let (a2, b2) = (a.try_clone()?, b.try_clone()?);
    let t = std::thread::spawn(move || copy_close(a2, b2));
    copy_close(b, a);
    let _ = t.join();
    Ok(())
}

fn serve_socket(machine: Arc<Machine>, path: &Path, port: u32, after: Option<Arc<Forwarder>>) -> Result<()> {
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path).with_context(|| format!("listen on {}", path.display()))?;
    std::thread::spawn(move || {
        for client in listener.incoming().flatten().map(PolledStream::from) {
            let connected = machine.client();
            let after = after.clone();
            std::thread::spawn(move || {
                let guest = match connected.0.host().connect(port) {
                    Ok(g) => g,
                    Err(e) => {
                        eprintln!("vsock port {}: {}", port, e);
                        return;
                    }
                };
                match after {
                    None => {
                        let _ = splice(client, guest);
                    }
                    Some(fwd) => {
                        let (c2, g2) = match (client.try_clone(), guest.try_clone()) {
                            (Ok(c), Ok(g)) => (c, g),
                            _ => return,
                        };
                        let up = std::thread::spawn(move || copy_close(c2, g2));
                        let mut client = client;
                        let mut guest = guest;
                        let _ = io::copy(&mut guest, &mut client);
                        fwd.reconcile();
                        let _ = client.shutdown(Shutdown::Write);
                        let _ = up.join();
                    }
                }
            });
        }
    });
    Ok(())
}

struct PortListener {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

struct Forwarder {
    machine: Arc<Machine>,
    listeners: Mutex<HashMap<(String, u16), PortListener>>,
    reconciling: Mutex<()>,
    menubar: MenuBar,
}

fn api_get(host: &Host, path: &str) -> Result<Vec<u8>> {
    let mut s = host.connect(vmproto::API_PORT)?;
    write!(s, "GET {} HTTP/1.1\r\nHost: fast-docker\r\nConnection: close\r\n\r\n", path)?;
    let mut r = BufReader::new(s);
    let mut status = String::new();
    r.read_line(&mut status)?;
    let mut length = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                length = v.trim().parse::<usize>().ok();
            }
        }
    }
    if !status.contains(" 200 ") {
        bail!("GET {}: {}", path, status.trim());
    }
    let mut body = vec![0u8; length.ok_or_else(|| anyhow!("GET {}: no Content-Length", path))?];
    r.read_exact(&mut body)?;
    Ok(body)
}

fn published(containers: &serde_json::Value) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    for c in containers.as_array().into_iter().flatten() {
        for p in c["Ports"].as_array().into_iter().flatten() {
            let (Some(port), Some("tcp")) = (p["PublicPort"].as_u64(), p["Type"].as_str()) else { continue };
            let ip = p["IP"].as_str().unwrap_or("");
            if ip.contains(':') {
                continue;
            }
            let ip = if ip.is_empty() { "0.0.0.0" } else { ip };
            let key = (ip.to_string(), port as u16);
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out
}

impl Forwarder {
    fn reconcile(self: &Arc<Self>) {
        let _guard = self.reconciling.lock().unwrap();
        let body = match api_get(&self.machine.host(), "/containers/json") {
            Ok(b) => b,
            Err(e) => {
                eprintln!("port forwarding: {:#}", e);
                return;
            }
        };
        let containers: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        self.menubar.show(Status::Running { containers: containers.as_array().map_or(0, Vec::len) });
        let want = published(&containers);
        let mut listeners = self.listeners.lock().unwrap();
        let gone: Vec<(String, u16)> = listeners.keys().filter(|k| !want.contains(k)).cloned().collect();
        for key in gone {
            if let Some(l) = listeners.remove(&key) {
                l.stop.store(true, Ordering::SeqCst);
                let _ = l.thread.join();
            }
        }
        for key in want {
            if listeners.contains_key(&key) {
                continue;
            }
            match TcpListener::bind((key.0.as_str(), key.1)) {
                Ok(l) => {
                    let stop = Arc::new(AtomicBool::new(false));
                    let fwd = self.clone();
                    let port = key.1;
                    let thread = std::thread::spawn({
                        let stop = stop.clone();
                        move || fwd.accept(l, port, stop)
                    });
                    listeners.insert(key, PortListener { stop, thread });
                }
                Err(e) => eprintln!("port forwarding: bind {}:{}: {}", key.0, key.1, e),
            }
        }
    }

    fn accept(&self, l: TcpListener, port: u16, stop: Arc<AtomicBool>) {
        let _ = l.set_nonblocking(true);
        while !stop.load(Ordering::SeqCst) {
            match l.accept() {
                Ok((client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let connected = self.machine.client();
                    std::thread::spawn(move || {
                        let Ok(mut guest) = connected.0.host().connect(vmproto::FORWARD_PORT) else { return };
                        if writeln!(guest, "{}", port).is_err() {
                            return;
                        }
                        let client = unsafe { UnixStream::from_raw_fd(client.into_raw_fd()) };
                        let _ = splice(client, guest);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => {
                    eprintln!("port forwarding: accept on {}: {}", port, e);
                    return;
                }
            }
        }
    }

    fn watch_events(self: Arc<Self>) {
        loop {
            if let Ok(mut s) = self.machine.host().connect(vmproto::API_PORT) {
                let req = "GET /events?filters=%7B%22type%22%3A%5B%22container%22%5D%7D HTTP/1.1\r\nHost: fast-docker\r\n\r\n";
                if s.write_all(req.as_bytes()).is_ok() {
                    let mut buf = [0u8; 8192];
                    while matches!(s.read(&mut buf), Ok(n) if n > 0) {
                        self.reconcile();
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

fn wait_ready(host: &Host) -> Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if api_get(host, "/_ping").is_ok() {
            return Ok(());
        }
        if host.stopped() {
            bail!("virtual machine stopped during boot");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("fast-docker inside the virtual machine did not answer within {:?}", START_TIMEOUT)
}

fn boot_host(paths: &Paths, cpus: usize, memory: u64) -> Result<Arc<Host>> {
    let config = configure(paths, cpus, memory)?;
    let host = Arc::new(Host::boot(&config, memory << 20)?);
    wait_ready(&host)?;
    std::thread::spawn({
        let host = host.clone();
        move || host.fit_memory()
    });
    Ok(host)
}

fn vmhost_main(args: &[String]) -> Result<i32> {
    let paths = Paths::new()?;
    let (cpus, memory) = start_flags(args)?;
    fs::write(paths.file("vmhost.pid"), std::process::id().to_string())?;
    let menubar = MenuBar::launch();
    menubar.show(Status::Starting);
    let boot = || boot_host(&paths, cpus, memory);
    let machine = Arc::new(Machine { host: RwLock::new(boot()?), clients: AtomicUsize::new(0), last_used: Mutex::new(Instant::now()) });
    let fwd = Arc::new(Forwarder { machine: machine.clone(), listeners: Mutex::new(HashMap::new()), reconciling: Mutex::new(()), menubar });
    fwd.reconcile();
    std::thread::spawn({
        let fwd = fwd.clone();
        move || fwd.watch_events()
    });
    serve_socket(machine.clone(), &paths.run_sock, vmproto::EXEC_PORT, Some(fwd))?;
    serve_socket(machine.clone(), &paths.docker_sock, vmproto::API_PORT, None)?;
    while !machine.host().stopped() {
        if machine.unused_for(IDLE_BEFORE_RESTART) && machine.host().allowance.lock().unwrap().worth_restarting() {
            machine.restart_if_idle(boot)?;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = fs::remove_file(&paths.run_sock);
    let _ = fs::remove_file(&paths.docker_sock);
    let _ = fs::remove_file(paths.file("vmhost.pid"));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_image_is_rebuilt_only_after_a_failure_or_a_new_guest() {
        let dir = std::env::temp_dir().join(format!("fast-docker-vm-image-{}", std::process::id()));
        let (share, image) = (dir.join("share"), dir.join("vm"));
        fs::create_dir_all(&share).unwrap();
        let runs = || fs::read_to_string(image.join("runs")).unwrap_or_default().lines().count();
        fs::write(share.join("guest"), "one").unwrap();
        fs::write(share.join("vm-assets.sh"), "echo run >>\"$1/runs\"\ngrep -v broken \"$2\" >\"$1/initrd.gz\" || { echo no network >&2; exit 1; }\n").unwrap();

        prepare_vm_image(&share, &image).unwrap();
        prepare_vm_image(&share, &image).unwrap();
        assert_eq!(runs(), 1);

        fs::write(share.join("guest"), "broken").unwrap();
        let error = prepare_vm_image(&share, &image).unwrap_err().to_string();
        assert!(error.contains("no network") && error.contains("ALPINE_MIRROR"), "{error}");

        fs::write(share.join("guest"), "one").unwrap();
        prepare_vm_image(&share, &image).unwrap();
        assert_eq!(runs(), 3);
        assert_eq!(fs::read_to_string(image.join("initrd.gz")).unwrap(), "one\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn published_ports_keep_ipv4_tcp_once() {
        let v = serde_json::json!([
            {"Ports": [
                {"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
                {"IP": "::", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
                {"IP": "127.0.0.1", "PrivatePort": 53, "PublicPort": 5353, "Type": "udp"},
                {"PrivatePort": 443, "Type": "tcp"}
            ]},
            {"Ports": [{"IP": "127.0.0.1", "PrivatePort": 6379, "PublicPort": 6379, "Type": "tcp"}]}
        ]);
        assert_eq!(published(&v), vec![("0.0.0.0".to_string(), 8080), ("127.0.0.1".to_string(), 6379)]);
    }

    #[test]
    fn host_nameservers_include_loopback_resolvers_once() {
        let conf = "# generated\nnameserver 127.0.2.2\nnameserver ::ffff:7f00:202\nnameserver 1.1.1.1\nnameserver 2606:4700:4700::1111\nnameserver bad host\nsearch lan\n";
        assert_eq!(host_nameservers(conf), ["127.0.2.2:53", "1.1.1.1:53", "[2606:4700:4700::1111]:53"].map(|s| s.parse().unwrap()));
    }

    #[test]
    fn config_directories_lose_links_even_before_they_exist() {
        assert_eq!(without_links(Path::new("/tmp/fast-docker-none/config")), Path::new("/private/tmp/fast-docker-none/config"));
    }

    #[test]
    fn start_flags_parse_both_forms() {
        assert_eq!(start_flags(&["--cpus".into(), "3".into(), "--memory=4096".into()]).unwrap(), (3, 4096));
        assert!(start_flags(&["--bogus".into()]).is_err());
    }

    #[test]
    fn machine_help_precedes_actions() {
        for command in ["start", "stop", "status", "rm"] {
            for flag in ["--help", "-h"] {
                let parsed = parse_machine(&[command.into(), flag.into()]).unwrap();
                assert!(matches!(parsed, MachineCommand::Help(usage) if usage.contains(&format!("machine {command}"))));
            }
        }
        for flags in [["-f", "--help"], ["-h", "--force"]] {
            let parsed = parse_machine(&["rm".into(), flags[0].into(), flags[1].into()]).unwrap();
            assert!(matches!(parsed, MachineCommand::Help(_)));
        }
    }

    #[test]
    fn machine_rejects_invalid_arguments_before_dispatch() {
        for args in ["stop extra", "status -f", "rm --force other", "start --cpus=0",
                     "start --memory", "start --memory 2G", "start --memory=17592186044416"] {
            assert!(parse_machine(&args.split_whitespace().map(String::from).collect::<Vec<_>>()).is_err(), "{args}");
        }
        assert!(matches!(parse_machine(&["rm".into()]), Ok(MachineCommand::Remove { force: false })));
        assert!(matches!(parse_machine(&["rm".into(), "--force".into()]), Ok(MachineCommand::Remove { force: true })));
    }
}
