//! How a door process leaves: retired while a tunnel is open, and handing its listeners to the successor it starts, seen from outside over real sockets.
#![cfg(unix)]
#![allow(clippy::tests_outside_test_module)]

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::state::{
    FrontDoorSession, FrontDoorState, RealDoorFs, read_front_door_state, write_front_door_session,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{HttpTarget, PooledHttpClient};
use agent_shim_os::process::session_of;
use http::{HeaderMap, Method};

/// How long any one step of a local door may take before the test says it never will.
const PATIENCE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);
const CAPABILITY: &str = "lifecycle-capability";
/// `agent-shim:lifecycle-capability`, as a client sends it to a proxy.
const PROXY_AUTHORIZATION: &str = "Basic YWdlbnQtc2hpbTpsaWZlY3ljbGUtY2FwYWJpbGl0eQ==";
/// Attempts each listener makes before the handover and again after the old door stopped accepting, so traffic crosses the whole of it on every one.
const ATTEMPTS_PER_PHASE: usize = 5;

fn wait_for<T>(what: &str, mut read: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(POLL);
    }
}

fn signal(name: &str, pid: u32) -> bool {
    let sent = Command::new("kill")
        .args([name, &pid.to_string()])
        .stderr(Stdio::null())
        .status();
    sent.expect("run kill").success()
}

/// A door process over a state root of its own, which this test process is registered with as a live launch. Every door it leads to is gone once it is dropped.
struct Door {
    root: PathBuf,
    paths: LayoutPaths,
    child: Child,
    serving: FrontDoorState,
}

impl Door {
    fn start(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("door-lifecycle-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).expect("mkdir");
        let paths = LayoutPaths::build(&root.join("state").to_string_lossy());
        let child = Command::new(env!("CARGO_BIN_EXE_agent-shim"))
            .arg("__frontdoor-supervisor")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", root.join("home"))
            .env("AGENT_SHIM_HOME", &paths.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // As a launcher starts it.
            .process_group(0)
            .spawn()
            .expect("spawn the supervisor");
        let mut door = Self {
            root,
            paths,
            child,
            serving: FrontDoorState::default(),
        };
        let pid = door.child.id();
        door.serving = wait_for("the door to serve", || {
            door.state().filter(|state| {
                state.supervisor_pid == Some(pid)
                    && state.port.is_some()
                    && state.connect_port.is_some()
                    && state.direct_port.is_some()
            })
        });
        let session = FrontDoorSession {
            pid: std::process::id(),
            started_at: 1_700_000_000_000,
            token: CAPABILITY.to_owned(),
            supervisor_pid: Some(pid),
            session_id: None,
            identity: None,
            models: None,
            config_dir: None,
            claude_version: None,
        };
        let sessions = Path::new(&door.paths.frontdoor_sessions_dir);
        write_front_door_session(&RealDoorFs, sessions, &session).expect("write the session");
        door
    }

    fn state(&self) -> Option<FrontDoorState> {
        let file = Path::new(&self.paths.frontdoor_state_file);
        read_front_door_state(&RealDoorFs, file, false).ok()?
    }

    fn connect_port(&self) -> u16 {
        self.serving.connect_port.expect("a CONNECT surface")
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().expect("poll the door").is_none()
    }

    /// Waits for the door to end and answers the status it ended with.
    fn exit_status(&mut self) -> Option<i32> {
        wait_for("the door to exit", || self.child.try_wait().expect("poll")).code()
    }
}

impl Drop for Door {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A successor is no child of this process, so it is waited for by its process id.
        if let Some(pid) = self.state().and_then(|state| state.supervisor_pid)
            && pid != self.child.id()
        {
            signal("-KILL", pid);
            let deadline = Instant::now() + PATIENCE;
            while signal("-0", pid) && Instant::now() < deadline {
                std::thread::sleep(POLL);
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A server that sends back what each connection sends it.
fn echo_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let port = listener.local_addr().expect("an address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().expect("clone");
                let mut reader = stream;
                let _ = std::io::copy(&mut reader, &mut writer);
            });
        }
    });
    port
}

fn dial(port: u16) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(PATIENCE))?;
    Ok(stream)
}

/// A blind tunnel through the door to `target`.
struct Tunnel(TcpStream);

impl Tunnel {
    fn open(connect_port: u16, target: u16) -> Self {
        let mut stream = dial(connect_port).expect("dial the CONNECT surface");
        write!(
            stream,
            "CONNECT 127.0.0.1:{target} HTTP/1.1\r\nHost: 127.0.0.1:{target}\r\nProxy-Authorization: {PROXY_AUTHORIZATION}\r\n\r\n"
        )
        .expect("ask for the tunnel");
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0_u8];
            stream.read_exact(&mut byte).expect("an answer");
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        Self(stream)
    }

    fn carries(&mut self, text: &str) {
        self.0.write_all(text.as_bytes()).expect("write");
        let mut echoed = vec![0_u8; text.len()];
        self.0.read_exact(&mut echoed).expect("the echo");
        assert_eq!(echoed, text.as_bytes());
    }
}

#[test]
fn a_door_has_no_terminal_of_its_launchers() {
    let door = Door::start("session");
    let pid = door.child.id();
    assert_eq!(session_of(pid).expect("the door's session"), pid);
}

#[test]
fn a_door_retired_with_a_tunnel_open_gives_up_its_port_and_stays_until_the_tunnel_ends() {
    let mut door = Door::start("drain");
    let port = door.connect_port();
    let mut tunnel = Tunnel::open(port, echo_port());
    tunnel.carries("before");

    signal("-TERM", door.child.id());
    wait_for("the door to stop naming itself the owner", || {
        door.state()
            .is_none_or(|state| state.supervisor_pid.is_none())
            .then_some(())
    });

    assert!(door.is_running());
    tunnel.carries("during");
    let refused = dial(port).expect_err("the port was given up");
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
    drop(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("a successor can bind it"));

    drop(tunnel);
    assert_eq!(door.exit_status(), Some(0));
}

/// Sends `head` to `port` on a connection of its own; anything that is not an HTTP answer is why.
fn asked(port: u16, head: &str) -> Result<(), String> {
    let mut stream = dial(port).map_err(|error| error.to_string())?;
    stream
        .write_all(head.as_bytes())
        .map_err(|error| error.to_string())?;
    let mut answer = [0_u8; 9];
    stream
        .read_exact(&mut answer)
        .map_err(|error| error.to_string())?;
    match &answer {
        b"HTTP/1.1 " => Ok(()),
        other => Err(String::from_utf8_lossy(other).into_owned()),
    }
}

/// Asks the provider listener for its health over a TLS connection of its own.
async fn healthy(target: &HttpTarget) -> Result<(), String> {
    let client = PooledHttpClient::new(Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(DoorLookup::with_custom_resolver(|_| async {
            Ok(vec![Ipv4Addr::LOCALHOST])
        })),
    )));
    let (path, headers) = ("/healthz", HeaderMap::new());
    let asked = client.send_bytes(target, Method::GET, path, headers, Vec::new().into());
    asked.await.map(|_| ()).map_err(|error| error.to_string())
}

/// One attempt at a listener.
type Attempt = Box<dyn Fn() -> Result<(), String> + Send>;

/// What the clients of one listener met while the door was replaced.
#[derive(Default)]
struct Traffic {
    /// The attempts that ended in each phase: before the handover, during it, and after the old door stopped accepting.
    attempts: [AtomicUsize; 3],
    unserved: Mutex<Vec<String>>,
}

#[test]
fn a_handover_refuses_no_connection_and_leaves_an_open_one_on_the_old_door() {
    let mut door = Door::start("handover");
    let old_pid = door.child.id();
    let mut tunnel = Tunnel::open(door.connect_port(), echo_port());
    tunnel.carries("before");
    let ca = std::fs::read_to_string(&door.paths.frontdoor_ca_cert_file).expect("a CA");
    let token = std::fs::read_to_string(&door.paths.frontdoor_control_token_file).expect("a token");

    let phase = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let mut target = HttpTarget::https("127.0.0.1", door.serving.port.expect("a provider port"));
    target.ca_only = true;
    target.extra_ca_pems = vec![ca];
    let connect = door.connect_port();
    let direct = door.serving.direct_port.expect("a direct port");
    let listeners: [(&str, Attempt); 3] = [
        ("provider", {
            let runtime = tokio::runtime::Runtime::new().expect("a runtime");
            Box::new(move || runtime.block_on(healthy(&target)))
        }),
        (
            "connect",
            Box::new(move || {
                let head = "CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: 127.0.0.1:9\r\n\r\n";
                asked(connect, head)
            }),
        ),
        (
            "direct",
            Box::new(move || asked(direct, "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")),
        ),
    ];
    let clients = listeners.map(|(name, attempt)| {
        let traffic = Arc::new(Traffic::default());
        let (met, phase, stop) = (Arc::clone(&traffic), Arc::clone(&phase), Arc::clone(&stop));
        let client = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let at = phase.load(Ordering::SeqCst);
                if let Err(why) = attempt() {
                    let mut unserved = met.unserved.lock().expect("lock");
                    unserved.push(format!("{name} in phase {at}: {why}"));
                }
                met.attempts[at].fetch_add(1, Ordering::SeqCst);
            }
        });
        (traffic, client)
    });
    let every_listener_was_asked = |at: usize| {
        let mut counts = clients
            .iter()
            .map(|(traffic, _)| traffic.attempts[at].load(Ordering::SeqCst));
        counts
            .all(|count| count >= ATTEMPTS_PER_PHASE)
            .then_some(())
    };

    wait_for("traffic before the handover", || {
        every_listener_was_asked(0)
    });
    phase.store(1, Ordering::SeqCst);
    signal("-USR2", old_pid);
    let successor = wait_for("the successor to own the state", || {
        let owner = door.state()?.supervisor_pid?;
        (owner != old_pid).then_some(owner)
    });
    // The old door says it is draining once it has stopped accepting, and from then on only the successor can answer.
    let draining = Path::new(&door.paths.frontdoor_draining_dir).join(old_pid.to_string());
    wait_for("the old door to drain", || draining.exists().then_some(()));
    phase.store(2, Ordering::SeqCst);
    wait_for("traffic after it", || every_listener_was_asked(2));
    stop.store(true, Ordering::SeqCst);
    for (traffic, client) in clients {
        client.join().expect("the client");
        let unserved = traffic.unserved.lock().expect("lock");
        assert!(unserved.is_empty(), "{unserved:?}");
    }

    let state = door.state().expect("a state");
    assert_eq!(state.supervisor_pid, Some(successor));
    assert_eq!(state.port, door.serving.port);
    assert_eq!(state.connect_port, door.serving.connect_port);
    assert_eq!(state.direct_port, door.serving.direct_port);
    let kept = std::fs::read_to_string(&door.paths.frontdoor_control_token_file);
    assert_eq!(kept.expect("a token"), token);

    assert!(door.is_running());
    tunnel.carries("after");
    drop(tunnel);
    assert_eq!(door.exit_status(), Some(0));
    assert!(signal("-0", successor), "the successor still serves");
}
