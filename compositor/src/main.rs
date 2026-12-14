//! The kellos GUI compositor (display server).
//!
//!   compositor [--backend auto|vk|fb|headless|host] [--fb /dev/fb0] [--size WxH]
//!              [--mode WxH] [--scale N] [--script FILE] [--exec PROGRAM]...
//!              [--terminal PROGRAM]
//!   compositor --vk-list
//!
//! vk: Vulkan to the monitor (VK_KHR_display) at the largest mode or --mode, the
//! desktop --scale times smaller (default mode height / 1080), evdev input.
//! fb: /dev/fb0 and /dev/input/event*. auto (default): vk, else fb. headless: no screen
//! (scripts, screenshots). host: a window on the host desktop (--features host).
//! --vk-list prints the GPUs, displays and modes Vulkan sees and exits.
//! --exec starts a client once the socket is up (repeatable). Clients find the socket
//! through $GUI_SOCKET (set for the programs started here) or at /tmp/gui-0.
//! Ctrl+Alt+T starts --terminal (default: `term` in the compositor's own directory).
//! Ctrl+Alt+Backspace quits. The taskbar's launcher menu offers the other programs in
//! the compositor's directory (`term` as Terminal, `demo` as Demo).
mod backend;
mod comp;
mod keymap;
mod panel;
mod script;

use backend::Backend;
use comp::Comp;
use proto::Socket;
use std::os::fd::AsRawFd;
use std::time::Duration;

struct Opts { backend: String, fb: String, size: (i32, i32), mode: Option<(u32, u32)>, scale: Option<u32>, script: Option<String>, exec: Vec<String>, terminal: Option<String> }

fn usage() -> ! {
    eprintln!("usage: compositor [--backend auto|vk|fb|headless|host] [--fb DEV] [--size WxH] [--mode WxH] [--scale N] [--script FILE] [--exec PROGRAM]... [--terminal PROGRAM]");
    eprintln!("       compositor --vk-list");
    std::process::exit(2);
}

fn parse() -> Opts {
    let mut o = Opts { backend: "auto".into(), fb: "/dev/fb0".into(), size: (1280, 800), mode: None, scale: None, script: None, exec: Vec::new(), terminal: None };
    let wxh = |v: String| -> (i32, i32) {
        let (w, h) = v.split_once('x').unwrap_or_else(|| usage());
        (w.parse().unwrap_or_else(|_| usage()), h.parse().unwrap_or_else(|_| usage()))
    };
    let mut a = std::env::args().skip(1);
    while let Some(arg) = a.next() {
        let mut val = || a.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--backend" => o.backend = val(),
            "--fb" => o.fb = val(),
            "--size" => o.size = wxh(val()),
            "--mode" => { let (w, h) = wxh(val()); o.mode = Some((w as u32, h as u32)); }
            "--scale" => o.scale = Some(val().parse().ok().filter(|&n| (1..=8).contains(&n)).unwrap_or_else(|| usage())),
            "--vk-list" => {
                if let Err(e) = backend::vk::list() { eprintln!("compositor: {}", e); std::process::exit(1); }
                std::process::exit(0);
            }
            "--script" => o.script = Some(val()),
            "--exec" => o.exec.push(val()),
            "--terminal" => o.terminal = Some(val()),
            _ => usage(),
        }
    }
    o
}

/// The launcher menu: the executables beside the compositor (and --terminal).
fn apps(terminal: Option<&str>) -> Vec<panel::App> {
    let mut apps = Vec::new();
    if let Some(t) = terminal { apps.push(panel::App { label: "Terminal".into(), argv: t.split_whitespace().map(String::from).collect(), ..Default::default() }); }
    let me = std::env::current_exe().ok();
    let dir = me.as_ref().and_then(|p| p.parent());
    let mut found: Vec<(String, String)> = dir.and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten()
        .filter_map(|e| {
            use std::os::unix::fs::PermissionsExt;
            let p = e.path();
            let m = e.metadata().ok()?;
            let name = p.file_name()?.to_str()?.to_string();
            let skip = !m.is_file() || m.permissions().mode() & 0o111 == 0 || Some(&p) == me.as_ref() || name.contains('.') || name.starts_with("compositor") || name == "wlbridge";
            (!skip).then(|| (name, p.to_string_lossy().into_owned()))
        }).collect();
    found.sort();
    for (name, path) in found {
        if terminal.is_some_and(|t| t.split_whitespace().next() == Some(path.as_str())) { continue; }
        let label = match name.as_str() { "term" => "Terminal".to_string(), "demo" => "Demo".to_string(), "edit" => "Text Editor".to_string(), "files" => "Files".to_string(), "firefox" => "Firefox".to_string(), n => n.to_string() };
        apps.push(panel::App { label, argv: vec![path], ..Default::default() });
    }
    // On kellos: shut down and restart, the orderly way (BusyBox poweroff/reboot ask
    // init, which is the kernel: every program is asked to exit, disks are synced).
    // Not on another OS (host tests), where they'd mean that machine.
    if std::fs::read_to_string("/proc/version").is_ok_and(|v| v.starts_with("kellos")) {
        apps.push(panel::App { label: "Restart".into(), argv: vec!["/bin/reboot".into()],
            confirm: Some("Click again to restart".into()), sep: true });
        apps.push(panel::App { label: "Shut Down".into(), argv: vec!["/bin/poweroff".into()],
            confirm: Some("Click again to shut down".into()), sep: false });
    }
    apps
}

fn spawn(argv: &[String]) {
    if argv.is_empty() { return; }
    // Their output goes where ours does (/tmp/gui.log), not to our stdout: that is the
    // console, which is slow (every byte goes out the serial port) and not on screen.
    match std::process::Command::new(&argv[0]).args(&argv[1..]).stdout(std::io::stderr()).spawn() {
        Ok(c) => eprintln!("compositor: started {} (pid {})", argv[0], c.id()),
        Err(e) => eprintln!("compositor: can't start {}: {}", argv[0], e),
    }
}

/// Put what changed on screen.
fn show(comp: &mut Comp, be: &mut dyn Backend) {
    if be.composites() {
        if comp.has_damage() {
            be.present_scene(&comp.scene());
            comp.scene_done();
        }
    } else {
        let r = comp.render();
        if !r.is_empty() { be.present(comp.frame(), &r); }
    }
}

fn run(mut be: Box<dyn Backend>, o: Opts) -> std::io::Result<()> {
    let path = proto::socket_path();
    let listener = Socket::listen(&path)?;
    std::env::set_var("GUI_SOCKET", &path);
    let (w, h) = be.size();
    let mut comp = Comp::new(w, h);
    eprintln!("compositor: {}x{}, listening on {}", w, h, path);
    let mut script = match &o.script { Some(p) => Some(script::Script::load(p)?), None => None };
    // Ctrl+Alt+T's program: --terminal, else `term` beside this executable.
    let terminal = o.terminal.clone().or_else(|| {
        let t = std::env::current_exe().ok()?.with_file_name("term");
        t.is_file().then(|| t.to_string_lossy().into_owned())
    });
    comp.panel.apps = apps(terminal.as_deref());
    for e in &o.exec { spawn(&e.split_whitespace().map(String::from).collect::<Vec<_>>()); }
    let mut inputs = Vec::new();
    let mut actions = Vec::new();
    // The script's first step runs right away.
    let mut script_wait: Option<Duration> = script.as_ref().map(|_| Duration::ZERO);
    loop {
        show(&mut comp, be.as_mut());
        // Children that exited (clients we started).
        while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}

        let clients = comp.client_fds();
        let bfds = be.fds();
        let mut pfds: Vec<libc::pollfd> = std::iter::once(listener.as_raw_fd()).chain(clients.iter().map(|c| c.1)).chain(bfds.iter().copied())
            .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
        let timeout = [be.timeout(), script_wait, Some(comp.next_tick())].into_iter().flatten().min();
        let ms = timeout.map_or(-1, |d| d.as_millis().min(60_000) as i32);
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, ms) };
        if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(std::io::Error::last_os_error());
        }
        let ready = |i: usize| n > 0 && pfds[i].revents != 0;
        if ready(0) {
            match listener.accept() {
                Ok(s) => { comp.add_client(s); }
                Err(e) => eprintln!("compositor: accept: {}", e),
            }
        }
        for (i, &(key, _)) in clients.iter().enumerate() {
            if ready(1 + i) { comp.client_readable(key); }
        }
        be.input(&mut inputs);
        for i in inputs.drain(..) { comp.input(i); }
        if let Some(s) = script.as_mut() {
            script_wait = s.step(&comp, &mut actions);
            for a in actions.drain(..) {
                match a {
                    script::Action::Input(i) => comp.input(i),
                    script::Action::Spawn(argv) => spawn(&argv),
                    script::Action::Screenshot(p) => {
                        show(&mut comp, be.as_mut());
                        match comp.screenshot(&p) {
                            Ok(()) => eprintln!("compositor: screenshot {}", p),
                            Err(e) => eprintln!("compositor: screenshot {}: {}", p, e),
                        }
                    }
                }
            }
            if s.done() && script_wait.is_none() { script = None; }
        }
        comp.tick();
        comp.reap_dead();
        if comp.quit { break; }
        for argv in std::mem::take(&mut comp.launch) { spawn(&argv); }
        if std::mem::take(&mut comp.new_terminal) {
            match &terminal {
                Some(t) => spawn(&t.split_whitespace().map(String::from).collect::<Vec<_>>()),
                None => eprintln!("compositor: Ctrl+Alt+T: no terminal (--terminal PROGRAM)"),
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    eprintln!("compositor: bye");
    Ok(())
}

fn main() {
    let o = parse();
    // The console must come back even if we crash.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |i| { backend::console::restore(); hook(i) }));
    // A client dying mid-send must not kill us.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let r = match o.backend.as_str() {
        "vk" | "auto" => {
            let vo = backend::vk::Opts { mode: o.mode, scale: o.scale };
            match backend::vk::Vk::open(&vo) {
                Ok(vk) => run(Box::new(vk), o),
                Err(e) if o.backend == "auto" => {
                    eprintln!("compositor: no Vulkan display ({}), using {}", e, o.fb);
                    backend::fb::Fb::open(&o.fb).and_then(|fb| run(Box::new(fb), o))
                }
                Err(e) => Err(e),
            }
        }
        "fb" => backend::fb::Fb::open(&o.fb).and_then(|fb| run(Box::new(fb), o)),
        "headless" => {
            let (w, h) = o.size;
            run(Box::new(backend::headless::Headless { width: w, height: h }), o)
        }
        #[cfg(feature = "host")]
        "host" => {
            let (w, h) = o.size;
            backend::host::main(w, h, move |be| {
                if let Err(e) = run(be, o) { eprintln!("compositor: {}", e); }
            });
            Ok(())
        }
        b => {
            eprintln!("compositor: unknown backend {} (host needs --features host)", b);
            std::process::exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("compositor: {}", e);
        std::process::exit(1);
    }
}
