//! `SIGUSR2` zero-downtime listening-socket handover protocol and safe Unix `SCM_RIGHTS` implementation.

#[cfg(unix)]
use agent_shim_core::spawn_fault;
use std::future::Future;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
#[cfg(unix)]
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use agent_shim_net::http_client::ListenSource;
use serde_json::{Value, json};

/// Version of the handover protocol messages (`HANDOVER_MESSAGE_VERSION`).
pub const HANDOVER_MESSAGE_VERSION: u64 = 1;
/// Marker field identifying handover messages on the channel (`HANDOVER_MESSAGE_KIND`).
pub const HANDOVER_MESSAGE_KIND: &str = "agent-shim-door-handover";
/// Environment variable carrying the Unix domain handover socket path to a spawned successor.
pub const HANDOVER_SOCKET_ENV: &str = "AGENT_SHIM_HANDOVER_SOCKET";
/// The variable Node sets for a child it opens a channel to, which only the successor of a door running on Node carries here.
pub const NODE_CHANNEL_ENV: &str = "NODE_CHANNEL_FD";

/// The three listening sockets handed over between a retiring door and its successor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HandoverListenerName {
    Provider,
    Connect,
    Direct,
}

impl HandoverListenerName {
    pub const ALL: [Self; 3] = [Self::Provider, Self::Connect, Self::Direct];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Connect => "connect",
            Self::Direct => "direct",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "provider" => Some(Self::Provider),
            "connect" => Some(Self::Connect),
            "direct" => Some(Self::Direct),
            _ => None,
        }
    }
}

/// Wire messages exchanged between the predecessor door and successor door.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoverMessage {
    Take { listener: HandoverListenerName },
    Listener { listener: HandoverListenerName },
    Serving,
}

impl HandoverMessage {
    #[must_use]
    pub fn to_json(self) -> Value {
        match self {
            Self::Take { listener } => json!({
                "kind": HANDOVER_MESSAGE_KIND,
                "version": HANDOVER_MESSAGE_VERSION,
                "type": "take",
                "listener": listener.as_str(),
            }),
            Self::Listener { listener } => json!({
                "kind": HANDOVER_MESSAGE_KIND,
                "version": HANDOVER_MESSAGE_VERSION,
                "type": "listener",
                "listener": listener.as_str(),
            }),
            Self::Serving => json!({
                "kind": HANDOVER_MESSAGE_KIND,
                "version": HANDOVER_MESSAGE_VERSION,
                "type": "serving",
            }),
        }
    }

    /// Parses and strictly validates one protocol message.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if obj.get("kind").and_then(Value::as_str) != Some(HANDOVER_MESSAGE_KIND) {
            return None;
        }
        if obj.get("version").and_then(Value::as_u64) != Some(HANDOVER_MESSAGE_VERSION) {
            return None;
        }
        let ty = obj.get("type").and_then(Value::as_str)?;
        match ty {
            "take" if obj.len() == 4 => {
                let l = obj.get("listener").and_then(Value::as_str)?;
                Some(Self::Take {
                    listener: HandoverListenerName::parse(l)?,
                })
            }
            "listener" if obj.len() == 4 => {
                let l = obj.get("listener").and_then(Value::as_str)?;
                Some(Self::Listener {
                    listener: HandoverListenerName::parse(l)?,
                })
            }
            "serving" if obj.len() == 3 => Some(Self::Serving),
            _ => None,
        }
    }
}

/// Outcome of attempting to hand listeners over to a successor door.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoverOutcome {
    Ok { successor_pid: u32 },
    Failed { reason: String },
}

/// Successor-side interface to the predecessor door that started it for handover.
pub trait Predecessor: Send + Sync {
    /// Requests the listening socket for `listener` from the predecessor door.
    fn take(
        &self,
        listener: HandoverListenerName,
    ) -> Pin<Box<dyn Future<Output = Result<ListenSource, String>> + Send + '_>>;

    /// Notifies the predecessor door that all three listeners are accepting and `state.json`
    /// now names this successor, then closes the channel.
    fn serving(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Container holding duplicated listening FDs for all three door surfaces on Unix.
#[cfg(unix)]
#[derive(Debug)]
pub struct HandoverFds {
    pub provider: Option<OwnedFd>,
    pub connect: Option<OwnedFd>,
    pub direct: Option<OwnedFd>,
}

#[cfg(unix)]
impl HandoverFds {
    fn take_fd(&mut self, listener: HandoverListenerName) -> Option<OwnedFd> {
        match listener {
            HandoverListenerName::Provider => self.provider.take(),
            HandoverListenerName::Connect => self.connect.take(),
            HandoverListenerName::Direct => self.direct.take(),
        }
    }
}

/// Predecessor client connecting over `AGENT_SHIM_HANDOVER_SOCKET` via `SCM_RIGHTS`.
#[cfg(unix)]
pub struct UnixPredecessor {
    stream: Arc<std::sync::Mutex<Option<std::os::unix::net::UnixStream>>>,
}

#[cfg(unix)]
impl std::fmt::Debug for UnixPredecessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnixPredecessor").finish_non_exhaustive()
    }
}

#[cfg(unix)]
impl UnixPredecessor {
    /// Connects to the Unix domain socket at `sock_path`.
    ///
    /// # Errors
    ///
    /// Returns an error string if connecting fails.
    pub fn connect(sock_path: &Path) -> Result<Self, String> {
        let stream = std::os::unix::net::UnixStream::connect(sock_path).map_err(|err| {
            format!(
                "failed to connect to handover socket {}: {err}",
                sock_path.display()
            )
        })?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        Ok(Self {
            stream: Arc::new(std::sync::Mutex::new(Some(stream))),
        })
    }
}

#[cfg(unix)]
impl Predecessor for UnixPredecessor {
    fn take(
        &self,
        listener: HandoverListenerName,
    ) -> Pin<Box<dyn Future<Output = Result<ListenSource, String>> + Send + '_>> {
        Box::pin(async move {
            let stream_arc = Arc::clone(&self.stream);
            tokio::task::spawn_blocking(move || {
                let guard = stream_arc
                    .lock()
                    .map_err(|_| "handover channel lock poisoned".to_owned())?;
                let Some(ref sock) = *guard else {
                    return Err(format!(
                        "the replaced door's channel closed before it handed over the {} listener",
                        listener.as_str()
                    ));
                };
                let req = HandoverMessage::Take { listener }.to_json().to_string();
                agent_shim_os::ipc::send_fds(sock, req.as_bytes(), &[]).map_err(|err| {
                    format!(
                        "the replaced door's channel failed before handing over {}: {err}",
                        listener.as_str()
                    )
                })?;

                let mut buf = [0u8; 4096];
                let (n, mut fds) = agent_shim_os::ipc::recv_fds(sock, &mut buf).map_err(|err| {
                    format!(
                        "the replaced door's channel closed before it handed over the {} listener ({err})",
                        listener.as_str()
                    )
                })?;
                if n == 0 {
                    return Err(
                        "the replaced door's channel closed before it handed over every listener"
                            .to_owned(),
                    );
                }
                let raw_text = String::from_utf8_lossy(&buf[..n]);
                let parsed = serde_json::from_str::<Value>(&raw_text)
                    .ok()
                    .and_then(|v| HandoverMessage::from_json(&v));
                let Some(HandoverMessage::Listener { listener: got }) = parsed else {
                    return Err(format!(
                        "the replaced door sent a handover message this door cannot use: {raw_text}"
                    ));
                };
                if got != listener || fds.len() != 1 {
                    return Err(format!(
                        "the replaced door sent listener {} ({} fds) when {} was asked for",
                        got.as_str(),
                        fds.len(),
                        listener.as_str()
                    ));
                }
                let fd = fds.remove(0);
                let std_listener = std::net::TcpListener::from(fd);
                Ok(ListenSource::Inherit(std_listener))
            })
            .await
            .map_err(|err| format!("handover task failed: {err}"))?
        })
    }

    fn serving(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let stream_arc = Arc::clone(&self.stream);
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut guard) = stream_arc.lock()
                    && let Some(sock) = guard.take()
                {
                    let msg = HandoverMessage::Serving.to_json().to_string();
                    let _ = agent_shim_os::ipc::send_fds(&sock, msg.as_bytes(), &[]);
                }
            })
            .await;
        })
    }
}

/// Checks `AGENT_SHIM_HANDOVER_SOCKET` and returns a [`Predecessor`] client when set and non-empty.
///
/// # Errors
///
/// Returns an error string if the variable is set on Unix but connecting fails, and if this process was started over Node's channel: the listeners offered there cannot be adopted, and a successor serving on other ports would move every address, so it ends and the predecessor lets its addresses go.
pub fn predecessor_from_env() -> Result<Option<Arc<dyn Predecessor>>, String> {
    #[cfg(unix)]
    {
        if std::env::var_os(NODE_CHANNEL_ENV).is_some() {
            return Err("the front door that started this one passes its listeners over Node's channel, which cannot be adopted; a door started once it has let its addresses go serves them".to_owned());
        }
        let Ok(sock_path) = std::env::var(HANDOVER_SOCKET_ENV) else {
            return Ok(None);
        };
        if sock_path.trim().is_empty() {
            return Ok(None);
        }
        let pred = UnixPredecessor::connect(Path::new(&sock_path))?;
        Ok(Some(Arc::new(pred)))
    }
    #[cfg(not(unix))]
    {
        Ok(None)
    }
}

#[cfg(unix)]
struct CleanupSocket<'a>(&'a Path);
#[cfg(unix)]
impl Drop for CleanupSocket<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

/// Serves one handover exchange over an already-bound `UnixListener` (`sock_path` is removed
/// cleanly on completion/failure). Used both directly in tests and by [`real_hand_over_listeners`].
#[cfg(unix)]
pub async fn serve_handover_listener(
    unix_listener: std::os::unix::net::UnixListener,
    sock_path: &Path,
    mut fds: HandoverFds,
    successor_pid: u32,
    budget: Duration,
) -> HandoverOutcome {
    let sock_buf = sock_path.to_path_buf();
    let deadline = tokio::time::Instant::now() + budget;

    let _cleanup = CleanupSocket(&sock_buf);

    // Awaited here, so a handover given up before the successor connects lets the listeners' descriptors go at once.
    let accepted = async {
        unix_listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(unix_listener)?;
        let (stream, _) = listener.accept().await?;
        stream.into_std()
    };
    let stream = match tokio::time::timeout_at(deadline, accepted).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            return HandoverOutcome::Failed {
                reason: format!("handover socket accept failed: {err}"),
            };
        }
        Err(_) => {
            return HandoverOutcome::Failed {
                reason: format!(
                    "successor {successor_pid} did not connect within {}ms",
                    budget.as_millis()
                ),
            };
        }
    };

    let work = tokio::task::spawn_blocking(move || {
        let _ = stream.set_nonblocking(false);
        let remaining = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_millis(1));
        let _ = stream.set_read_timeout(Some(remaining));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut buf = [0u8; 4096];
        loop {
            let (n, _) = match agent_shim_os::ipc::recv_fds(&stream, &mut buf) {
                Ok(res) => res,
                Err(err) => {
                    return HandoverOutcome::Failed {
                        reason: format!(
                            "successor {successor_pid} failed on handover channel ({err}) before it was serving"
                        ),
                    };
                }
            };
            if n == 0 {
                return HandoverOutcome::Failed {
                    reason: format!(
                        "successor {successor_pid} closed its channel before it was serving"
                    ),
                };
            }
            let raw_text = String::from_utf8_lossy(&buf[..n]);
            let parsed = serde_json::from_str::<Value>(&raw_text)
                .ok()
                .and_then(|v| HandoverMessage::from_json(&v));
            match parsed {
                Some(HandoverMessage::Serving) => {
                    return HandoverOutcome::Ok { successor_pid };
                }
                Some(HandoverMessage::Take { listener }) => {
                    let Some(fd) = fds.take_fd(listener) else {
                        return HandoverOutcome::Failed {
                            reason: format!(
                                "successor {successor_pid} requested listener {} twice",
                                listener.as_str()
                            ),
                        };
                    };
                    let reply = HandoverMessage::Listener { listener }.to_json().to_string();
                    if let Err(err) =
                        agent_shim_os::ipc::send_fds(&stream, reply.as_bytes(), &[fd.as_fd()])
                    {
                        return HandoverOutcome::Failed {
                            reason: format!(
                                "failed sending {} socket to successor {successor_pid}: {err}",
                                listener.as_str()
                            ),
                        };
                    }
                }
                _ => {
                    return HandoverOutcome::Failed {
                        reason: format!(
                            "successor {successor_pid} sent a message this door cannot read: {raw_text}"
                        ),
                    };
                }
            }
        }
    });

    match tokio::time::timeout_at(deadline, work).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => HandoverOutcome::Failed {
            reason: format!("handover task panicked: {err}"),
        },
        Err(_) => HandoverOutcome::Failed {
            reason: format!(
                "successor {successor_pid} was not serving within {}ms",
                budget.as_millis()
            ),
        },
    }
}

/// Where a handover's socket directory is made: a short fixed path, since a socket address holds about a hundred bytes and a state root can be longer than that.
#[cfg(unix)]
const HANDOVER_SOCKET_PARENT: &str = "/tmp";

/// How often a successor that has not served yet is checked for having ended.
#[cfg(unix)]
const SUCCESSOR_POLL: Duration = Duration::from_millis(50);

/// The directory holding one handover's socket, removed with it.
#[cfg(unix)]
struct SocketDir(std::path::PathBuf);

#[cfg(unix)]
impl SocketDir {
    /// Makes the directory owner-only and refuses one that exists, so nobody else can reach the socket in it or put one there.
    fn create() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        let path = Path::new(HANDOVER_SOCKET_PARENT).join(format!(
            "agent-shim-handover-{}",
            agent_shim_net::http_server::random_uuid_v4()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

#[cfg(unix)]
impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Production `SIGUSR2` handover: binds an owner-only Unix socket, spawns the detached successor
/// binary with `AGENT_SHIM_HANDOVER_SOCKET` and `AGENT_SHIM_HOME`, runs the `SCM_RIGHTS` exchange
/// within `budget`, and kills the successor on failure so the old door falls back safely to drain.
#[cfg(unix)]
pub async fn real_hand_over_listeners(
    log_path: &Path,
    home_root: &Path,
    command: &Path,
    args: &[String],
    fds: HandoverFds,
    budget: Duration,
) -> HandoverOutcome {
    if let Some(log_parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(log_parent);
    }

    let socket_dir = match SocketDir::create() {
        Ok(dir) => dir,
        Err(err) => {
            return HandoverOutcome::Failed {
                reason: format!("could not make the handover socket's directory: {err}"),
            };
        }
    };
    let sock_path = socket_dir.0.join("s");
    let unix_listener = match std::os::unix::net::UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(err) => {
            return HandoverOutcome::Failed {
                reason: format!("could not bind handover socket: {err}"),
            };
        }
    };
    let _ = agent_shim_os::fs::chmod_0600(&sock_path);

    let log_file_out = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        Ok(f) => f,
        Err(err) => {
            return HandoverOutcome::Failed {
                reason: format!("could not open frontdoor log for successor: {err}"),
            };
        }
    };
    let Ok(log_file_err) = log_file_out.try_clone() else {
        return HandoverOutcome::Failed {
            reason: "could not duplicate log handle".to_owned(),
        };
    };

    let os_args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
    let arg_refs: Vec<&std::ffi::OsStr> =
        os_args.iter().map(std::ffi::OsString::as_os_str).collect();
    let envs = vec![
        (
            std::ffi::OsString::from(HANDOVER_SOCKET_ENV),
            sock_path.as_os_str().to_os_string(),
        ),
        (
            std::ffi::OsString::from("AGENT_SHIM_HOME"),
            home_root.as_os_str().to_os_string(),
        ),
    ];

    let mut child =
        match agent_shim_os::process::spawn_detached(agent_shim_os::process::SpawnDetachedSpec {
            program: command.as_os_str(),
            args: &arg_refs,
            cwd: None,
            env_clear: false,
            envs: &envs,
            stdin: std::process::Stdio::null(),
            stdout: std::process::Stdio::from(log_file_out),
            stderr: std::process::Stdio::from(log_file_err),
        }) {
            Ok(c) => c,
            Err(err) => {
                return HandoverOutcome::Failed {
                    reason: spawn_fault::detached_failure("the successor front door", &err),
                };
            }
        };

    let successor_pid = child.id();
    let ended = async {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) | Err(_) => tokio::time::sleep(SUCCESSOR_POLL).await,
            }
        }
    };
    let outcome = tokio::select! {
        biased;
        outcome = serve_handover_listener(unix_listener, &sock_path, fds, successor_pid, budget) => outcome,
        status = ended => HandoverOutcome::Failed {
            reason: format!("successor {successor_pid} ended ({status}) before it was serving"),
        },
    };
    if !matches!(outcome, HandoverOutcome::Ok { .. }) {
        let _ = agent_shim_os::process::force_kill_pid(successor_pid);
        let _ = child.wait();
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use agent_shim_net::http_client::{ListenSource, empty_body, full_body};
    #[cfg(unix)]
    use agent_shim_net::http_server::{check_health_once, start_http_server};
    #[cfg(unix)]
    use http::Response;

    #[test]
    fn message_codec_enforces_kind_version_and_strict_fields() {
        let take = HandoverMessage::Take {
            listener: HandoverListenerName::Provider,
        };
        let encoded = take.to_json();
        assert_eq!(HandoverMessage::from_json(&encoded), Some(take));

        let bad_ver = json!({
            "kind": HANDOVER_MESSAGE_KIND,
            "version": 99,
            "type": "serving",
        });
        assert_eq!(HandoverMessage::from_json(&bad_ver), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_successor_that_ends_first_fails_the_handover_at_once_and_lets_the_listeners_go() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!("handover-ends-{}", std::process::id()));
        let arguments = ["-c".to_owned(), "exit 3".to_owned()];
        let outcome = tokio::time::timeout(
            Duration::from_secs(60),
            real_hand_over_listeners(
                &root.join("door.log"),
                &root,
                Path::new("/bin/sh"),
                &arguments,
                HandoverFds {
                    provider: Some(listener.into()),
                    connect: None,
                    direct: None,
                },
                Duration::from_secs(3600),
            ),
        )
        .await
        .expect("well before the budget");
        let HandoverOutcome::Failed { reason } = outcome else {
            panic!("{outcome:?}")
        };
        assert!(reason.contains("before it was serving"), "{reason}");
        std::net::TcpListener::bind(address).expect("the address is free again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scm_rights_handover_transfers_three_live_sockets_to_successor_preserving_ports() {
        let ok_handler: agent_shim_net::http_server::HttpServerHandler = Arc::new(|req, _, _| {
            Box::pin(async move {
                if req.uri().path() == "/healthz" {
                    Response::new(full_body("ok"))
                } else {
                    Response::builder().status(404).body(empty_body()).unwrap()
                }
            })
        });

        let p_old = start_http_server(
            ListenSource::PreferredPort(None),
            None,
            Arc::clone(&ok_handler),
        )
        .await
        .unwrap();
        let c_old = start_http_server(
            ListenSource::PreferredPort(None),
            None,
            Arc::clone(&ok_handler),
        )
        .await
        .unwrap();
        let d_old = start_http_server(
            ListenSource::PreferredPort(None),
            None,
            Arc::clone(&ok_handler),
        )
        .await
        .unwrap();

        let (p_port, c_port, d_port) = (p_old.port(), c_old.port(), d_old.port());
        let fds = HandoverFds {
            provider: Some(p_old.clone_listening_fd().await.unwrap()),
            connect: Some(c_old.clone_listening_fd().await.unwrap()),
            direct: Some(d_old.clone_listening_fd().await.unwrap()),
        };

        let dir =
            std::env::temp_dir().join(format!("agent-shim-handover-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("handover.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();

        let sock_clone = sock_path.clone();
        let server_task = tokio::spawn(async move {
            serve_handover_listener(listener, &sock_clone, fds, 4242, Duration::from_secs(5)).await
        });

        // Successor side connects, takes all 3 sockets, binds, verifies ports match, signals serving.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let pred = UnixPredecessor::connect(&sock_path).unwrap();
        let p_src = pred.take(HandoverListenerName::Provider).await.unwrap();
        let c_src = pred.take(HandoverListenerName::Connect).await.unwrap();
        let d_src = pred.take(HandoverListenerName::Direct).await.unwrap();

        let p_new = start_http_server(p_src, None, Arc::clone(&ok_handler))
            .await
            .unwrap();
        let c_new = start_http_server(c_src, None, Arc::clone(&ok_handler))
            .await
            .unwrap();
        let d_new = start_http_server(d_src, None, ok_handler).await.unwrap();
        assert_eq!(p_new.port(), p_port);
        assert_eq!(c_new.port(), c_port);
        assert_eq!(d_new.port(), d_port);

        pred.serving().await;
        assert_eq!(
            server_task.await.unwrap(),
            HandoverOutcome::Ok {
                successor_pid: 4242
            }
        );

        // Drain old listeners; successor continues serving all three ports seamlessly.
        p_old.drain().await;
        c_old.drain().await;
        d_old.drain().await;
        assert!(check_health_once(p_port, None, Duration::from_secs(2)).await);
        assert!(check_health_once(c_port, None, Duration::from_secs(2)).await);
        assert!(check_health_once(d_port, None, Duration::from_secs(2)).await);

        p_new.close().await;
        c_new.close().await;
        d_new.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
