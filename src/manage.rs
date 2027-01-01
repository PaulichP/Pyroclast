// Native process and installation management: start, stop, status, restart and update.
// Pure Rust (std only): no Python script is needed, and nothing here loads HIP unless start/restart asks for the runtime.
use crate::json::{q, J};
use crate::runtime::{self, InstallMeta};
use crate::ui::{pc, settings};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Dispatches one of the native management commands.
pub fn run(argv: &[String]) -> Result<(), String> {
    let Some(cmd) = argv.first().map(String::as_str) else { return Err("a command is needed".into()) };
    let args = &argv[1..];
    match cmd {
        "start" => start(args),
        "stop" => stop(args),
        "status" => status(args),
        "restart" => restart(args),
        "update" => update(args),
        _ => Err(format!("unknown command {cmd}")),
    }
}

#[derive(Default, Debug, PartialEq)]
struct StartArgs { name: Option<String>, model: Option<String>, given: Vec<String> }

fn parse_port(v: &str) -> Result<u16, String> {
    v.split(',').next().unwrap_or("").trim().parse::<u16>().map_err(|_| format!("--port: '{v}' is not a port"))
}

/// Splits `start [NAME] [--model MODEL] [engine options...]` into the label, model and engine options.
fn parse_start_args(args: &[String]) -> Result<StartArgs, String> {
    let mut i = 0;
    let mut name = None;
    if args.first().is_some_and(|a| !a.starts_with('-')) { name = Some(args[0].clone()); i = 1; }
    let mut model = None;
    let mut given = vec![];
    while i < args.len() {
        let a = &args[i];
        if a == "--model" || a == "-m" {
            let v = args.get(i + 1).ok_or_else(|| format!("{a} needs a value"))?;
            model = Some(v.clone());
            i += 2;
        } else if let Some(v) = a.strip_prefix("--model=") {
            if v.is_empty() { return Err("--model needs a value".into()); }
            model = Some(v.to_string());
            i += 1;
        } else { given.push(a.clone()); i += 1; }
    }
    Ok(StartArgs { name, model, given })
}

fn opt_value(args: &[String], key: &str) -> Option<String> {
    let flag = format!("--{key}");
    let eq = format!("--{key}=");
    for i in 0..args.len() {
        if args[i] == flag { return args.get(i + 1).cloned(); }
        if let Some(v) = args[i].strip_prefix(&eq) { return Some(v.to_string()); }
    }
    None
}

/// Where the server described by a command line answers: (host, port).
fn address_of(args: &[String]) -> (String, u16) {
    let bind = opt_value(args, "bind").unwrap_or_else(|| "127.0.0.1".into());
    let host = if matches!(bind.as_str(), "0.0.0.0" | "::" | "localhost") { "127.0.0.1".to_string() } else { bind };
    let port = opt_value(args, "port").and_then(|v| parse_port(&v).ok()).unwrap_or(8083);
    (host, port)
}

/// Whether --ui was switched on in this command line (--ui, --ui on, or --ui=on).
fn ui_enabled(args: &[String]) -> bool {
    let mut on = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--ui" {
            match args.get(i + 1).map(String::as_str) {
                Some("off") => { on = false; i += 2; continue; }
                Some("on") => { on = true; i += 2; continue; }
                _ => { on = true; }
            }
        } else if let Some(v) = a.strip_prefix("--ui=") { on = v != "off"; }
        i += 1;
    }
    on
}

fn redact(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut hide = false;
    for a in args {
        if hide { out.push("...".into()); hide = false; continue; }
        if a == "--api-key" { out.push(a.clone()); hide = true; }
        else if a.starts_with("--api-key=") { out.push("--api-key=...".into()); }
        else { out.push(a.clone()); }
    }
    out
}

fn shown(args: &[String]) -> String {
    redact(args).iter().map(|x| if x.is_empty() || x.contains(' ') { format!("{x:?}") } else { x.clone() }).collect::<Vec<_>>().join(" ")
}

fn extract_api_key(args: &[String]) -> Option<String> {
    for i in 0..args.len() {
        if args[i] == "--api-key" { return args.get(i + 1).cloned().filter(|v| v != "..."); }
        if let Some(v) = args[i].strip_prefix("--api-key=") { return Some(v.to_string()).filter(|v| v != "..."); }
    }
    None
}

fn clean_restart_args(args: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--api-key" {
            if args.get(i + 1).map(String::as_str) == Some("...") { i += 2; continue; }
        }
        if args[i] == "--api-key=..." { i += 1; continue; }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn settings_root() -> PathBuf {
    let data = runtime::data_dir();
    if data.join("settings.json").is_file() { return data; }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(root) = exe.ancestors().find(|d| d.join("pyroclast.ps1").is_file() || d.join("pyroclast.sh").is_file()) {
            if root.join("settings.json").is_file() { return root.to_path_buf(); }
        }
        if let Some(par) = exe.parent() {
            if par.join("settings.json").is_file() { return par.to_path_buf(); }
            if let Some(grand) = par.parent() {
                if grand.join("settings.json").is_file() { return grand.to_path_buf(); }
            }
        }
    }
    data
}

/// Options from settings.json, filtered to known names and plain values, without overriding the command line.
fn settings_opts(name_key: &str, given: &[String]) -> Vec<String> {
    let root = settings_root();
    let flat = settings::args(&settings::load(&root, name_key));
    let mut have: HashSet<String> = HashSet::new();
    for x in given {
        if let Some(rest) = x.strip_prefix("--") { have.insert(rest.split('=').next().unwrap_or(rest).to_string()); }
    }
    let mut out = vec![];
    let mut i = 0;
    while i + 1 < flat.len() {
        let k = flat[i].strip_prefix("--").unwrap_or(&flat[i]).to_string();
        if !have.contains(&k) { out.push(flat[i].clone()); out.push(flat[i + 1].clone()); }
        i += 2;
    }
    out
}

#[derive(Clone, Debug, Default)]
struct RunState { pid: u32, name: Option<String>, model: Option<String>, host: String, port: u16, args: Vec<String> }

fn run_path() -> PathBuf { runtime::data_dir().join("run").join("server.json") }

fn read_run_state() -> Option<RunState> {
    let text = fs::read_to_string(run_path()).ok()?;
    let j = J::parse(text.trim()).ok()?;
    let pid = j.get("pid").and_then(J::num).map(|n| n as u32)?;
    let args = j.get("args").map(|a| a.arr().iter().filter_map(J::str).map(str::to_string).collect()).unwrap_or_default();
    Some(RunState {
        pid,
        name: j.get("name").and_then(J::str).map(str::to_string),
        model: j.get("model").and_then(J::str).map(str::to_string),
        host: j.get("host").and_then(J::str).map(str::to_string).unwrap_or_else(|| "127.0.0.1".into()),
        port: j.get("port").and_then(J::num).map(|n| n as u16).unwrap_or(8083),
        args,
    })
}

fn write_private(path: &Path, body: &str) -> Result<(), String> {
    if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?; }
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    f.write_all(body.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_run_state(st: &RunState) -> Result<(), String> {
    let args: Vec<String> = st.args.iter().map(|a| q(a)).collect();
    let body = format!("{{\"pid\":{},\"name\":{},\"model\":{},\"host\":{},\"port\":{},\"args\":[{}]}}\n",
        st.pid, q(st.name.as_deref().unwrap_or("")), q(st.model.as_deref().unwrap_or("")), q(&st.host), st.port, args.join(","));
    write_private(&run_path(), &body)
}

#[derive(Clone, Debug)]
struct Srv { pid: u32, args: Vec<String> }

#[cfg(target_os = "linux")]
fn servers() -> Vec<Srv> {
    let mut out = vec![];
    let me = std::process::id();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            if pid == me || !pc::is_us(pid) { continue; }
            let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else { continue };
            let args: Vec<String> = raw.split(|b| *b == 0).filter(|b| !b.is_empty()).map(|b| String::from_utf8_lossy(b).into_owned()).collect();
            if args.get(1).map(String::as_str) == Some("serve") { out.push(Srv { pid, args }); }
        }
    }
    out.sort_by_key(|s| s.pid);
    out
}

#[cfg(windows)]
fn split_cmdline(line: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quoted = false;
    for c in line.chars() {
        if c == '"' { quoted = !quoted; }
        else if c.is_whitespace() && !quoted { if !cur.is_empty() { out.push(std::mem::take(&mut cur)); } }
        else { cur.push(c); }
    }
    if !cur.is_empty() { out.push(cur); }
    out
}

#[cfg(windows)]
fn servers() -> Vec<Srv> {
    let mut out = vec![];
    let script = "Get-CimInstance Win32_Process -Filter \"Name='pyroclast.exe'\" | ForEach-Object { $_.ProcessId.ToString() + \"`t\" + $_.ExecutablePath + \"`t\" + $_.CommandLine }";
    if let Ok(o) = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).stdin(Stdio::null()).output() {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let mut p = line.splitn(3, '\t');
            let (Some(pid), Some(_path), Some(cmd)) = (p.next(), p.next(), p.next()) else { continue };
            let Ok(pid) = pid.trim().parse::<u32>() else { continue };
            if pid == std::process::id() || !pc::is_us(pid) { continue; }
            let args = split_cmdline(cmd);
            if args.iter().any(|a| a == "serve") { out.push(Srv { pid, args }); }
        }
    }
    if out.is_empty() {
        if let Some(s) = read_run_state() { if pc::is_us(s.pid) { out.push(Srv { pid: s.pid, args: vec![] }); } }
    }
    out
}

#[cfg(not(any(windows, target_os = "linux")))]
fn servers() -> Vec<Srv> {
    read_run_state().filter(|s| pc::is_us(s.pid)).map(|s| vec![Srv { pid: s.pid, args: s.args }]).unwrap_or_default()
}

#[cfg(unix)]
extern "C" { fn kill(pid: i32, sig: i32) -> i32; }

#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    extern "C" { fn setsid() -> i32; }
    unsafe {
        cmd.pre_exec(|| { if setsid() < 0 { return Err(std::io::Error::last_os_error()); } Ok(()) });
    }
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    cmd.creation_flags(0x0000_0008 | 0x0000_0200);
}

fn apply_managed_env(cmd: &mut Command) {
    let Some(lib) = runtime::runtime_lib_env() else { return };
    let Some(rocm) = Path::new(&lib).parent().map(Path::to_path_buf) else { return };
    let selected = std::env::var_os("PYROCLAST_ROCM").map(PathBuf::from).or_else(crate::hip::rocm_dir).is_some_and(|p| p == rocm);
    if !selected { return; }
    cmd.env("PYROCLAST_ROCM", &rocm);
    #[cfg(not(windows))]
    {
        let old = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
        let mut parts = vec![PathBuf::from(&lib)];
        parts.extend(std::env::split_paths(&old).filter(|p| p != Path::new(&lib)));
        if let Ok(joined) = std::env::join_paths(parts) { cmd.env("LD_LIBRARY_PATH", joined); }
    }
}

fn say(name: &str, text: &str) {
    let line = format!("[{name}] {text}");
    println!("{line}");
    let logs = runtime::data_dir().join("logs");
    let _ = fs::create_dir_all(&logs);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(logs.join("start.log")) { let _ = writeln!(f, "{line}"); }
}

fn port_in_use(host: &str, port: u16) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else { return false };
    addrs.into_iter().any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok())
}

fn http_get(host: &str, port: u16, path: &str) -> Option<(u16, String)> {
    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n").as_bytes()).ok()?;
    let mut b = vec![];
    let _ = s.take(2 << 20).read_to_end(&mut b);
    let text = String::from_utf8_lossy(&b);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse::<u16>().ok()).unwrap_or(0);
    Some((code, body.to_string()))
}

fn health(host: &str, port: u16) -> Option<J> {
    let (code, body) = http_get(host, port, "/health")?;
    if code != 200 && code != 503 { return None; }
    let j = J::parse(body.trim()).ok()?;
    (j.get("engine").and_then(J::str) == Some("pyroclast")).then_some(j)
}

fn open_page(name: &str, host: &str, port: u16, ui_on: bool, given: &[String]) {
    if ui_on { say(name, &format!("the page: http://{host}:{port}")); return; }
    if std::env::var("PYROCLAST_PAGE").ok().as_deref() == Some("0") { return; }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut c = Command::new(exe);
    c.args(["ui", "--aside", "on"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(k) = extract_api_key(given).or_else(|| std::env::var("PYROCLAST_API_KEY").ok().filter(|s| !s.is_empty())) { c.env("PYROCLAST_API_KEY", k); }
    apply_managed_env(&mut c);
    detach(&mut c);
    if c.spawn().is_err() { say(name, "the page could not be started"); return; }
    #[cfg(not(windows))]
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        say(name, "the page: http://127.0.0.1:8090 (from another PC: ssh -L 8090:127.0.0.1:8090)");
    }
}

fn tail(path: &Path, n: usize, given: &[String]) {
    let Ok(mut f) = File::open(path) else { return };
    let len = f.metadata().map_or(0, |m| m.len());
    let start = len.saturating_sub(64 << 10);
    let mut b = vec![];
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_to_end(&mut b).is_err() { return }
    let text = String::from_utf8_lossy(&b);
    let lines: Vec<&str> = text.lines().collect();
    let key = extract_api_key(given);
    for line in &lines[lines.len().saturating_sub(n)..] {
        let line = key.as_deref().map_or_else(|| (*line).to_string(), |k| line.replace(k, "..."));
        println!("{line}");
    }
}

fn settings_and_start(name: &str, model: &str, given: &[String], again: bool) -> Result<(), String> {
    match runtime::ensure_hip_runtime() {
        Ok(_) => {}
        Err(e) => {
            if runtime::has_hip_runtime().is_some() { eprintln!("warning: {e}"); }
            else { return Err(e); }
        }
    }
    let key = name;
    let opts = settings_opts(key, given);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut line = vec![exe.to_string_lossy().into_owned(), "serve".into(), "--model".into(), model.to_string()];
    line.extend(opts.iter().cloned());
    line.extend(given.iter().cloned());
    let (host, port) = address_of(&line);
    let ui_on = ui_enabled(&line);
    if !again {
        if servers().iter().any(|s| s.args == line) {
            open_page(name, &host, port, ui_on, given);
            say(name, "already running");
            return Ok(());
        }
    }
    if let Err(e) = stop_servers() { return Err(e); }
    if port_in_use(&host, port) { return Err(format!("port {port} is used by another program")); }
    let data = runtime::data_dir();
    let logs = data.join("logs");
    fs::create_dir_all(&logs).map_err(|e| format!("{}: {e}", logs.display()))?;
    for f in ["server", "engine"] {
        let from = logs.join(format!("{f}.log"));
        if from.exists() {
            let to = logs.join(format!("{f}.prev.log"));
            let _ = fs::remove_file(&to);
            let _ = fs::rename(&from, &to);
        }
    }
    let out = File::create(logs.join("server.log")).map_err(|e| format!("{}: {e}", logs.join("server.log").display()))?;
    let err = File::create(logs.join("engine.log")).map_err(|e| format!("{}: {e}", logs.join("engine.log").display()))?;
    let mut shown_args = opts.clone();
    shown_args.extend(given.iter().cloned());
    say(name, &format!("starting Pyroclast ({model}) on http://{host}:{port}/v1{}", if shown_args.is_empty() { String::new() } else { format!(", options: {}", shown(&shown_args)) }));
    let mut cmd = Command::new(&exe);
    cmd.args(["serve", "--model", model]).args(&opts).args(given);
    cmd.stdin(Stdio::null()).stdout(Stdio::from(out)).stderr(Stdio::from(err));
    apply_managed_env(&mut cmd);
    detach(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("Pyroclast could not be started: {e}"))?;
    let pid = child.id();
    let red = redact(given);
    let state = RunState { pid, name: Some(name.to_string()), model: Some(model.to_string()), host: host.clone(), port, args: red };
    write_run_state(&state)?;
    open_page(name, &host, port, ui_on, given);
    for i in 1..=300 {
        std::thread::sleep(Duration::from_secs(1));
        if let Ok(Some(status)) = child.try_wait() {
            let code = status.code().map_or_else(|| "signal".to_string(), |c| c.to_string());
            say(name, &format!("exited during start (code {code}); see {}", logs.join("engine.log").display()));
            tail(&logs.join("engine.log"), 8, given);
            return Err(format!("Pyroclast exited during start (code {code})"));
        }
        if let Some(h) = health(&host, port) {
            if h.get("status").and_then(J::str) == Some("ok") {
                let ctx = h.get("max_ctx").and_then(J::num).map_or(String::new(), |n| format!(", context {}", n as u64));
                let experts = h.get("total_experts").and_then(J::num).filter(|n| *n > 0.0).and_then(|t| h.get("vram_experts").and_then(J::num).map(|v| format!(", {} of {} experts in VRAM", v as u64, t as u64))).unwrap_or_default();
                say(name, &format!("ready after {i} s (Pyroclast{ctx}{experts})"));
                return Ok(());
            }
        }
    }
    say(name, "not ready after 5 min");
    Err("Pyroclast was not ready after 5 min".into())
}

/// `pyroclast start [NAME] [--model MODEL] [engine options...]`
pub fn start(args: &[String]) -> Result<(), String> {
    let p = parse_start_args(args)?;
    let model = p.model.clone().or_else(|| p.name.clone()).unwrap_or_else(|| "nemochonk".into());
    let name = p.name.clone().unwrap_or_else(|| model.clone());
    settings_and_start(&name, &model, &p.given, false)
}

#[cfg(target_os = "linux")]
fn pid_is_serve(pid: u32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).ok().is_some_and(|raw| {
        let args: Vec<Vec<u8>> = raw.split(|b| *b == 0).filter(|b| !b.is_empty()).map(|b| b.to_vec()).collect();
        args.get(1).is_some_and(|a| a.as_slice() == b"serve")
    })
}
#[cfg(not(target_os = "linux"))]
fn pid_is_serve(_pid: u32) -> bool { true }

fn stop_servers() -> Result<(), String> {
    let mut pids: BTreeSet<u32> = servers().into_iter().map(|s| s.pid).collect();
    if let Some(st) = read_run_state() {
        if pc::is_us(st.pid) && (pids.is_empty() || pid_is_serve(st.pid)) { pids.insert(st.pid); }
    }
    let state = run_path();
    if pids.is_empty() { let _ = fs::remove_file(&state); return Ok(()); }
    #[cfg(not(windows))]
    {
        for &pid in &pids { unsafe { kill(pid as i32, 15); } }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if pids.iter().all(|&p| pc::over(p)) { let _ = fs::remove_file(&state); return Ok(()); }
            std::thread::sleep(Duration::from_millis(250));
        }
        for &pid in &pids { if !pc::over(pid) { unsafe { kill(pid as i32, 9); } } }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(15) {
            if pids.iter().all(|&p| pc::over(p)) { let _ = fs::remove_file(&state); return Ok(()); }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("the running Pyroclast process does not end".into())
    }
    #[cfg(windows)]
    {
        for &pid in &pids { if !pc::over(pid) { pc::end(pid)?; } }
        let _ = fs::remove_file(&state);
        Ok(())
    }
}

/// `pyroclast stop`
pub fn stop(_args: &[String]) -> Result<(), String> {
    stop_servers()
}

/// `pyroclast status`
pub fn status(_args: &[String]) -> Result<(), String> {
    println!("Pyroclast {}", crate::VERSION);
    println!("data dir: {}", runtime::data_dir().display());
    match runtime::has_hip_runtime() {
        Some(p) => println!("HIP runtime: {}", p.display()),
        None => println!("HIP runtime: not found"),
    }
    let runs = servers();
    if runs.is_empty() { println!("nothing is running"); return Ok(()); }
    for s in runs {
        let (host, port) = address_of(&s.args);
        let model = opt_value(&s.args, "model").unwrap_or_else(|| "nemochonk".into());
        let st = health(&host, port).and_then(|h| h.get("status").and_then(J::str).map(str::to_string)).unwrap_or_else(|| "does not answer".into());
        println!("running: {model} on http://{host}:{port}/v1 ({st})");
    }
    Ok(())
}

/// `pyroclast restart [NAME] [--model MODEL] [options]`
pub fn restart(args: &[String]) -> Result<(), String> {
    let p = parse_start_args(args)?;
    let old = read_run_state();
    let mut name = p.name.clone().or_else(|| old.as_ref().and_then(|o| o.name.clone()));
    let model = match (&p.model, &p.name, &old) {
        (Some(m), _, _) => m.clone(),
        (None, Some(n), Some(o)) if o.name.as_deref() == Some(n.as_str()) => o.model.clone().unwrap_or_else(|| n.clone()),
        (None, Some(n), _) => n.clone(),
        (None, None, Some(o)) => o.model.clone().unwrap_or_else(|| "nemochonk".into()),
        (None, None, None) => "nemochonk".into(),
    };
    if name.is_none() { name = Some(model.clone()); }
    let mut given = if !p.given.is_empty() { p.given.clone() } else { old.as_ref().map(|o| clean_restart_args(&o.args)).unwrap_or_default() };
    // If there is no run/server.json (for example a server started by the page), recover from its command line.
    if old.is_none() && p.model.is_none() && p.name.is_none() && p.given.is_empty() {
        if let Some(s) = servers().into_iter().next() {
            if let Some(m) = opt_value(&s.args, "model") { given = clean_restart_args(&command_options(&s.args)); return settings_and_start(&m, &m, &given, true); }
        }
    }
    settings_and_start(name.as_deref().unwrap_or(&model), &model, &given, true)
}

fn command_options(args: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut i = 0;
    let mut started = false;
    let mut skip = false;
    while i < args.len() {
        let a = &args[i];
        if !started { if a == "serve" { started = true; } i += 1; continue; }
        if skip { skip = false; i += 1; continue; }
        if a == "--model" { skip = true; i += 1; continue; }
        if a.starts_with("--model=") { i += 1; continue; }
        out.push(a.clone());
        i += 1;
    }
    out
}

// ------------------------------------------------------------------------------------------------ update

fn container() -> bool { Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() }

fn source_checkout() -> bool {
    if let Ok(exe) = std::env::current_exe() {
        if exe.ancestors().skip(1).take(6).any(|d| d.join("Cargo.toml").is_file() && d.join("src").join("main.rs").is_file()) { return true; }
    }
    false
}

fn managed_meta() -> Option<InstallMeta> {
    let meta = runtime::install_meta()?;
    if container() { return None; }
    let data = runtime::data_dir();
    let explicit = std::env::var_os("PYROCLAST_DATA_DIR").is_some_and(|v| !v.is_empty());
    let inside = std::env::current_exe().ok().is_some_and(|exe| {
        let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        canon(&exe).starts_with(canon(&data))
    });
    (inside || explicit).then_some(meta)
}

fn print_update_instructions() {
    println!("This Pyroclast installation is not managed by the native installer, so `pyroclast update` will not replace its binary.");
    if container() {
        println!("It seems to run in a Docker container: update the image or rebuild it, for example `docker compose pull && docker compose up -d`, or build with `docker compose build`.");
    } else if source_checkout() {
        println!("This is a source checkout: update the repository and build again with `git pull && cargo build --release`.");
    } else {
        println!("It was installed by your package manager or by hand: update it with your package manager (for example `sudo pacman -Syu pyroclast` or `sudo apt update && sudo apt install --only-upgrade pyroclast`), or reinstall it with install.sh / install.ps1 from the release page.");
        println!("Manual binary installs live on https://github.com/{}/releases", runtime::default_repo());
    }
}

fn with_v(s: &str) -> String {
    let s = s.trim();
    if s.starts_with('v') { s.to_string() } else { format!("v{s}") }
}

fn version_of(s: &str) -> String { s.trim().trim_start_matches('v').to_string() }

fn version_key(v: &str) -> Vec<u64> {
    version_of(v).split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect()
}

fn infer_tag(sums: &[(String, String)]) -> Option<String> {
    let mut tags: Vec<String> = vec![];
    for (name, _) in sums {
        if !runtime::valid_filename(name) || name.starts_with("pyroclast-hip-runtime-") { continue; }
        let Some(rest) = name.strip_prefix("pyroclast-") else { continue };
        let markers = ["-linux-x86_64-", "-windows-x64-"];
        for m in markers {
            if let Some((tag, _)) = rest.split_once(m) {
                if !tag.is_empty() && !tags.iter().any(|t| t == tag) { tags.push(tag.to_string()); }
            }
        }
    }
    tags.into_iter().max_by_key(|t| (version_key(t), t.starts_with('v')))
}

fn github_latest_tag(prerelease: bool) -> Result<String, String> {
    let repo = runtime::default_repo();
    let url = if prerelease { format!("https://api.github.com/repos/{repo}/releases") } else { format!("https://api.github.com/repos/{repo}/releases/latest") };
    let text = crate::ui::fetch::text(&url).map_err(|e| format!("could not check releases at {url}: {e}"))?;
    let j = J::parse(&text).map_err(|e| format!("invalid answer from {url}: {e}"))?;
    if prerelease {
        let arr = j.arr();
        let tag = arr.iter().filter(|r| !r.get("draft").is_some_and(J::is_true)).find_map(|r| r.get("tag_name").and_then(J::str))
            .or_else(|| arr.first().and_then(|r| r.get("tag_name").and_then(J::str))).ok_or_else(|| format!("no release was listed at {url}"))?;
        Ok(with_v(tag))
    } else {
        j.get("tag_name").and_then(J::str).map(with_v).ok_or_else(|| format!("no tag_name in answer from {url}"))
    }
}

fn target_order(chip: Option<&str>) -> Vec<String> {
    let chip = chip.map(|c| c.trim().to_ascii_lowercase()).filter(|c| !c.is_empty());
    let family = runtime::chip_family(chip.as_deref().unwrap_or("")).to_string();
    let mut targets = vec![];
    if let Some(c) = chip { targets.push(c); }
    if !targets.contains(&family) { targets.push(family); }
    if !targets.contains(&"all".to_string()) { targets.push("all".to_string()); }
    targets
}

fn select_binary_asset(sums: &[(String, String)], tag: &str, chip: Option<&str>) -> Option<(String, String, String)> {
    let tags = { let a = with_v(tag); let b = version_of(tag); if a == b { vec![a] } else { vec![a, b] } };
    let (plat, suf) = if cfg!(windows) { ("windows-x64", ".zip") } else { ("linux-x86_64", ".tar.gz") };
    for target in target_order(chip) {
        for tg in &tags {
            let name = format!("pyroclast-{tg}-{plat}-{target}{suf}");
            if !runtime::valid_filename(&name) { continue; }
            if let Some((_, sha)) = sums.iter().find(|(n, _)| n == &name) { return Some((name, sha.clone(), target)); }
        }
    }
    None
}

fn find_binary(dir: &Path, bin_name: &str) -> Option<PathBuf> {
    let direct = dir.join(bin_name);
    if direct.is_file() { return Some(direct); }
    fn walk(dir: &Path, bin_name: &str, depth: usize) -> Option<PathBuf> {
        if depth == 0 { return None; }
        let mut entries: Vec<_> = fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in &entries { if p.file_name().is_some_and(|n| n == bin_name) && p.is_file() { return Some(p.clone()); } }
        for p in &entries { if p.is_dir() { if let Some(found) = walk(p, bin_name, depth - 1) { return Some(found); } } }
        None
    }
    walk(dir, bin_name, 4)
}

fn install_atomic(staged: &Path, target: &Path) -> Result<(), String> {
    let dir = target.parent().ok_or_else(|| format!("{}: no folder", target.display()))?;
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let tmp = dir.join(format!(".{name}.new"));
    let _ = fs::remove_file(&tmp);
    fs::copy(staged, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|e| format!("{}: {e}", tmp.display()))?;
    }
    #[cfg(windows)]
    {
        let old = dir.join(format!("{name}.old"));
        let _ = fs::remove_file(&old);
        if target.exists() { fs::rename(target, &old).map_err(|e| format!("{}: {e}", target.display()))?; }
        if let Err(e) = fs::rename(&tmp, target) {
            let _ = fs::rename(&old, target);
            return Err(format!("{}: {e}", target.display()));
        }
        let _ = fs::remove_file(&old);
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        fs::rename(&tmp, target).map_err(|e| format!("{}: {e}", target.display()))?;
        Ok(())
    }
}

fn ensure_bin_link(target: &Path, bin_name: &str) -> Result<(), String> {
    let bdir = runtime::bin_dir();
    let link = bdir.join(bin_name);
    let target = std::path::absolute(target).unwrap_or_else(|_| target.to_path_buf());
    if link == target { return Ok(()); }
    fs::create_dir_all(&bdir).map_err(|e| format!("{}: {e}", bdir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        if link.is_symlink() { let _ = fs::remove_file(&link); }
        if !link.exists() {
            symlink(&target, &link).map_err(|e| format!("{}: {e}", link.display()))?;
        } else if fs::canonicalize(&link).ok() != fs::canonicalize(&target).ok() {
            eprintln!("warning: {} exists and is not a symlink to {}; it was left unchanged", link.display(), target.display());
        }
    }
    #[cfg(not(unix))]
    let _ = target;
    Ok(())
}

/// `pyroclast update [--check] [--version TAG] [--prerelease]`
pub fn update(args: &[String]) -> Result<(), String> {
    let usage = "usage: pyroclast update [--check] [--version TAG] [--prerelease]";
    let mut check = false;
    let mut prerelease = false;
    let mut version_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "--check" => check = true,
            "--prerelease" => prerelease = true,
            "--version" => {
                let v = args.get(i + 1).ok_or_else(|| "--version needs a value".to_string())?.clone();
                version_arg = Some(v);
                i += 1;
            }
            _ if a.starts_with("--version=") => version_arg = Some(a["--version=".len()..].to_string()),
            _ => return Err(format!("update: unknown option '{a}'\n{usage}")),
        }
        i += 1;
    }
    let meta = match managed_meta() {
        Some(m) => m,
        None => { print_update_instructions(); return Ok(()); }
    };
    let env_feed = std::env::var("PYROCLAST_FEED").ok().map(|s| s.trim().trim_end_matches('/').to_string()).filter(|s| !s.is_empty());
    let mut fetched: Option<(String, Vec<(String, String)>)> = None;
    let (tag, feed) = if let Some(feed) = env_feed {
        let sums_url = format!("{feed}/SHA256SUMS.txt");
        let text = crate::ui::fetch::text(&sums_url).map_err(|e| format!("could not read {sums_url}: {e}"))?;
        let sums = runtime::parse_sha256sums(&text);
        let tag = match &version_arg { Some(v) => with_v(v), None => infer_tag(&sums).ok_or_else(|| format!("could not tell the release tag from {sums_url}: pass --version TAG"))? };
        fetched = Some((text, sums));
        (tag, feed)
    } else if let Some(v) = &version_arg {
        let tag = with_v(v);
        let feed = runtime::feed_url_for(&tag);
        (tag, feed)
    } else {
        let tag = github_latest_tag(prerelease)?;
        let feed = runtime::release_feed(&tag);
        (tag, feed)
    };
    let current = meta.version.clone().map(|v| version_of(&v)).filter(|v| !v.is_empty()).unwrap_or_else(|| crate::VERSION.to_string());
    let target = version_of(&tag);
    let same = current == target;
    if check {
        println!("installed: {current}");
        println!("available: {target}");
        if same { println!("Already up to date ({current})."); } else { println!("Update available: {current} -> {target}"); }
        return Ok(());
    }
    if same && version_arg.is_none() {
        println!("Already up to date ({current}).");
        return Ok(());
    }
    let sums = match fetched {
        Some((_, s)) => s,
        None => {
            let url = format!("{feed}/SHA256SUMS.txt");
            let text = crate::ui::fetch::text(&url).map_err(|e| format!("could not read {url}: {e}"))?;
            runtime::parse_sha256sums(&text)
        }
    };
    let chip = runtime::detect_local_chip();
    let (asset, sha, target_used) = select_binary_asset(&sums, &tag, chip.as_deref()).ok_or_else(|| format!("no Pyroclast archive for this system and card was listed in {feed}/SHA256SUMS.txt"))?;
    let data = runtime::data_dir();
    let tmp = data.join(".tmp");
    fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let archive = tmp.join(&asset);
    let url = format!("{feed}/{asset}");
    runtime::download_checked(&url, &archive, &sha)?;
    let stage = tmp.join("update-stage");
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    if let Err(e) = runtime::safe_extract_tar_gz(&archive, &stage) { let _ = fs::remove_dir_all(&stage); let _ = fs::remove_file(&archive); return Err(e); }
    let bin_name = if cfg!(windows) { "pyroclast.exe" } else { "pyroclast" };
    let Some(staged) = find_binary(&stage, bin_name) else {
        let _ = fs::remove_dir_all(&stage); let _ = fs::remove_file(&archive);
        return Err(format!("{asset} does not contain a {bin_name} executable"));
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755));
    }
    let smoke = Command::new(&staged).arg("--version").stdin(Stdio::null()).output().map_err(|e| format!("the downloaded {} could not be run: {e}", staged.display()))?;
    if !smoke.status.success() {
        let _ = fs::remove_dir_all(&stage); let _ = fs::remove_file(&archive);
        return Err(format!("the downloaded executable failed its --version check: {}", String::from_utf8_lossy(&smoke.stderr).trim()));
    }
    let install_dir = data.join("bin");
    let target_path = install_dir.join(bin_name);
    if let Err(e) = install_atomic(&staged, &target_path) { let _ = fs::remove_dir_all(&stage); let _ = fs::remove_file(&archive); return Err(e); }
    ensure_bin_link(&target_path, bin_name)?;
    let new_meta = InstallMeta {
        version: Some(target.clone()),
        repo: Some(runtime::default_repo()),
        feed: Some(feed.clone()),
        target: Some(target_used),
        asset: Some(asset.clone()),
        managed: true,
    };
    runtime::save_install_meta(&new_meta)?;
    let _ = fs::remove_dir_all(&stage);
    let _ = fs::remove_file(&archive);
    println!("Updated Pyroclast to {target} ({asset}).");
    if !servers().is_empty() { println!("Run: pyroclast restart"); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

    #[test] fn parses_start_arguments() {
        let p = parse_start_args(&s(&["qwen4", "--model", "qwen4-4bit", "--ctx", "65536", "--ui", "--port", "18083"])).unwrap();
        assert_eq!(p.name.as_deref(), Some("qwen4"));
        assert_eq!(p.model.as_deref(), Some("qwen4-4bit"));
        assert_eq!(p.given, s(&["--ctx", "65536", "--ui", "--port", "18083"]));
        let p = parse_start_args(&s(&["--model=gemma-31b", "--api-key", "secret"])).unwrap();
        assert_eq!(p.name, None);
        assert_eq!(p.model.as_deref(), Some("gemma-31b"));
        assert_eq!(p.given, s(&["--api-key", "secret"]));
        assert!(parse_start_args(&s(&["--model"])).is_err());
    }

    #[test] fn reads_address_and_ui() {
        assert_eq!(address_of(&s(&["pyroclast", "serve", "--model", "x"])), ("127.0.0.1".into(), 8083));
        assert_eq!(address_of(&s(&["pyroclast", "serve", "--bind", "0.0.0.0", "--port", "8080,8081"])), ("127.0.0.1".into(), 8080));
        assert_eq!(address_of(&s(&["serve", "--bind", "192.168.1.5", "--port=9000"])), ("192.168.1.5".into(), 9000));
        assert!(ui_enabled(&s(&["serve"])) == false);
        assert!(ui_enabled(&s(&["serve", "--ui"])));
        assert!(ui_enabled(&s(&["serve", "--ui", "on", "--port", "1"])));
        assert!(!ui_enabled(&s(&["serve", "--ui", "off"])));
        assert!(!ui_enabled(&s(&["serve", "--ui=off"])));
    }

    #[test] fn redacts_api_keys() {
        let a = s(&["--ctx", "4096", "--api-key", "secret123", "--ui", "--api-key=another"]);
        let r = redact(&a);
        assert_eq!(r, s(&["--ctx", "4096", "--api-key", "...", "--ui", "--api-key=..."]));
        assert!(!shown(&a).contains("secret123") && !shown(&a).contains("another"));
        assert_eq!(shown(&s(&["--api-key", "topsecret"])), "--api-key ...");
        assert_eq!(extract_api_key(&a).as_deref(), Some("secret123"));
        assert_eq!(clean_restart_args(&s(&["--ctx", "4096", "--api-key", "...", "--x", "1"])), s(&["--ctx", "4096", "--x", "1"]));
    }

    #[test] fn selects_binary_names() {
        let sha = "b".repeat(64);
        let sums = vec![
            ("pyroclast-v1.2.3-linux-x86_64-all.tar.gz".to_string(), sha.clone()),
            ("pyroclast-v1.2.3-linux-x86_64-gfx110x.tar.gz".to_string(), sha.clone()),
            ("pyroclast-v1.2.3-linux-x86_64-gfx1100.tar.gz".to_string(), sha.clone()),
            ("pyroclast-1.2.3-linux-x86_64-gfx120x.tar.gz".to_string(), sha.clone()),
        ];
        if !cfg!(windows) {
            assert_eq!(select_binary_asset(&sums, "v1.2.3", Some("gfx1100")).unwrap().0, "pyroclast-v1.2.3-linux-x86_64-gfx1100.tar.gz");
            assert_eq!(select_binary_asset(&sums, "1.2.3", Some("gfx1103")).unwrap().0, "pyroclast-v1.2.3-linux-x86_64-gfx110x.tar.gz");
            assert_eq!(select_binary_asset(&sums, "1.2.3", Some("gfx1200")).unwrap().0, "pyroclast-1.2.3-linux-x86_64-gfx120x.tar.gz");
            assert_eq!(select_binary_asset(&sums, "v1.2.3", Some("gfx1030")).unwrap().0, "pyroclast-v1.2.3-linux-x86_64-all.tar.gz");
            assert!(select_binary_asset(&sums, "v9.9.9", None).is_none());
        }
        assert_eq!(infer_tag(&sums).as_deref(), Some("v1.2.3"));
        assert_eq!(version_of("v1.2.3"), "1.2.3");
        assert_eq!(with_v("1.2.3"), "v1.2.3");
    }

    #[test] fn installs_into_temp_folder() {
        let d = std::env::temp_dir().join(format!("pyroclast-manage-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let staged = d.join("staged");
        fs::write(&staged, b"#!/bin/sh\necho pyroclast test\n").unwrap();
        let target = d.join("bin").join("pyroclast");
        install_atomic(&staged, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"#!/bin/sh\necho pyroclast test\n");
        assert!(target.is_file());
        let _ = fs::remove_dir_all(&d);
    }
}
