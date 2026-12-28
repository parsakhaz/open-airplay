//! Mirroring this PC to an Apple TV: the bundled Go sender (`open-airplay-sender -stdio`) spoken to in
//! JSON lines. Requests go in on stdin with an id; replies come back with that id, and the sender pushes
//! a "state" line whenever its status changes. Pairing keys are the sender's own (Windows Credential
//! Manager, keyed by the TV's device id), so a TV paired with the command-line sender is not asked again.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use crate::mirror_options::SenderCapabilities;
use crate::mirror_targets::MirrorTargets;

/// What the device page shows for mirroring.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorPhase {
    #[default]
    Idle,
    Connecting,
    /// The TV shows a code (or has a password) and is waiting for it.
    Code,
    Mirroring,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MirrorStatus {
    pub phase: MirrorPhase,
    /// The TV's address: the join key with the device list.
    pub target: Option<String>,
    /// The TV's name as the device list shows it.
    pub device: Option<String>,
    /// While phase is Code: "pin" (shown on the TV) or "password" (set on the TV).
    pub credential: Option<String>,
    /// One plain sentence: a wrong code, an unreachable TV, a session that ended. Never raw errors.
    pub message: Option<String>,
    /// While phase is Error: why, in a few words for the TV's row ("Didn't answer").
    pub reason: Option<String>,
    /// Unix time in ms when video started flowing.
    pub since_ms: Option<u64>,
    /// While mirroring: this PC's sound was meant to go but isn't reaching the TV (video goes on).
    pub no_sound: bool,
}

/// What the app publishes ("mirror-status" event, mirror_status command): one entry per TV this PC
/// is mirroring to, connecting to, or that just failed or ended. Empty when nothing is going on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MirrorSnapshot {
    pub targets: Vec<MirrorStatus>,
}

impl MirrorSnapshot {
    fn of(targets: &MirrorTargets) -> Self {
        MirrorSnapshot { targets: targets.statuses() }
    }

    /// Some TV is connecting, asking for a code, or mirroring: the tray offers Stop sending.
    pub fn is_sending(&self) -> bool {
        self.targets.iter().any(|t| matches!(t.phase, MirrorPhase::Connecting | MirrorPhase::Code | MirrorPhase::Mirroring))
    }
}

/// The parts of the sender's status line the app uses (docs/control-protocol.md).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SenderState {
    pub state: String,
    #[serde(default)]
    pub streams: Vec<SenderStream>,
    #[serde(default)]
    pub errors: Vec<SenderError>,
}

/// A target's latest failure. `kind` picks the words; `message` is only for the log.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SenderError {
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SenderStream {
    #[serde(default)]
    pub device: String,
    pub device_ip: String,
    pub state: String,
    #[serde(default)]
    pub credential_kind: String,
    /// Why sound isn't reaching the TV, when it was meant to (for the log; the panel says it plainly).
    #[serde(default)]
    pub audio_error: String,
}

/// A display this PC can mirror, in the sender's capture order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    pub index: i32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// What the session asks its owner to do after a state line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUp {
    None,
    /// The code was wrong and the TV dropped the attempt: connect again so it shows a new code.
    Reconnect,
}

/// One mirroring session, driven by the sender's lines. Pure: no process, no clock beyond `now_ms`.
#[derive(Debug, Default)]
pub struct MirrorSession {
    pub(crate) epoch: u64,
    pub(crate) stopping: bool,
    status: MirrorStatus,
    /// A connect is in flight: state lines written before its reply may predate it.
    awaiting_reply: bool,
    code_sent: bool,
}

impl MirrorSession {
    pub fn status(&self) -> &MirrorStatus {
        &self.status
    }

    /// Connecting, waiting for a code, or mirroring (not idle after an end, not failed).
    pub fn is_active(&self) -> bool {
        self.status.target.is_some() && !matches!(self.status.phase, MirrorPhase::Error | MirrorPhase::Idle)
    }

    fn name(&self) -> String {
        self.status.device.clone().unwrap_or_else(|| "the TV".into())
    }

    pub fn begin(&mut self, target: &str, name: &str) {
        self.stopping = false;
        self.status = MirrorStatus {
            phase: MirrorPhase::Connecting,
            target: Some(target.into()),
            device: Some(name.into()).filter(|n: &String| !n.is_empty()),
            ..Default::default()
        };
        self.awaiting_reply = true;
        self.code_sent = false;
    }

    /// A connect (first try, or again after a wrong code) is being sent.
    pub fn reconnecting(&mut self) {
        self.awaiting_reply = true;
    }

    pub fn connect_replied(&mut self, ok: bool, error_kind: &str) {
        self.awaiting_reply = false;
        if !ok && self.status.target.is_some() {
            let message = words_for(error_kind, &self.name());
            self.fail(message, reason_for(error_kind));
        }
    }

    pub fn code_sent(&mut self) {
        self.code_sent = true;
        if self.status.phase == MirrorPhase::Code {
            self.status.phase = MirrorPhase::Connecting;
        }
    }

    pub fn on_state(&mut self, line: &SenderState, now_ms: u64) -> FollowUp {
        let Some(target) = self.status.target.clone() else { return FollowUp::None };
        // A state line before the new connect reply can still describe the previous session.
        if self.stopping || self.awaiting_reply || !self.is_active() {
            return FollowUp::None;
        }
        if let Some(stream) = line.streams.iter().find(|s| s.device_ip == target) {
            if self.status.device.is_none() && !stream.device.is_empty() {
                self.status.device = Some(stream.device.clone());
            }
            match stream.state.as_str() {
                // Once a code is sent the sender leaves pin_required at once, so a prompt seen after
                // that predates the code. A new prompt only follows a reconnect, which resets code_sent.
                "pin_required" if !self.code_sent => {
                    self.status.phase = MirrorPhase::Code;
                    self.status.credential = Some(if stream.credential_kind.is_empty() { "pin".into() } else { stream.credential_kind.clone() });
                }
                "pin_required" => {}
                "streaming" => {
                    self.status.phase = MirrorPhase::Mirroring;
                    self.status.credential = None;
                    self.status.message = None;
                    self.status.since_ms.get_or_insert(now_ms);
                    self.status.no_sound = !stream.audio_error.is_empty();
                }
                _ => {
                    if self.status.phase != MirrorPhase::Code {
                        self.status.phase = MirrorPhase::Connecting;
                    }
                }
            }
            return FollowUp::None;
        }
        let kind = line.errors.iter().find(|e| e.target == target).map(|e| e.kind.as_str());
        let name = self.name();
        match kind {
            Some("wrong_code") if self.code_sent => {
                let password = self.status.credential.as_deref() == Some("password");
                self.status.phase = MirrorPhase::Connecting;
                self.status.message = Some(if password {
                    "That password didn't work. Try again.".into()
                } else {
                    format!("That code didn't work. Enter the new code shown on {name}.")
                });
                self.code_sent = false;
                self.awaiting_reply = true;
                FollowUp::Reconnect
            }
            Some("ended") => {
                self.ended(&name);
                FollowUp::None
            }
            Some(kind) => {
                self.fail(words_for(kind, &name), reason_for(kind));
                FollowUp::None
            }
            None if self.status.phase == MirrorPhase::Mirroring => {
                self.ended(&name);
                FollowUp::None
            }
            None => {
                self.fail(format!("Couldn't mirror to {name}."), reason_for("failed"));
                FollowUp::None
            }
        }
    }

    /// The TV ended the session: keep it listed, idle, with a note.
    fn ended(&mut self, name: &str) {
        self.status = MirrorStatus {
            phase: MirrorPhase::Idle,
            target: self.status.target.take(),
            device: self.status.device.take(),
            message: Some(format!("Mirroring to {name} ended.")),
            ..Default::default()
        };
    }

    /// The user pressed Stop and the sender confirmed.
    pub fn stopped(&mut self) {
        self.status = MirrorStatus::default();
        self.awaiting_reply = false;
        self.code_sent = false;
    }

    /// The sender process ended without being asked to.
    pub fn sender_exited(&mut self) {
        if self.is_active() {
            self.fail("Mirroring stopped unexpectedly. Try again.".into(), "Stopped unexpectedly");
        }
    }

    fn fail(&mut self, message: String, reason: &str) {
        self.status.phase = MirrorPhase::Error;
        self.status.reason = Some(reason.into());
        self.status.credential = None;
        self.status.since_ms = None;
        self.status.message = Some(message);
        self.awaiting_reply = false;
        self.code_sent = false;
    }
}

/// One plain sentence for a sender error kind; the raw text stays in mirror.log.
pub fn words_for(kind: &str, name: &str) -> String {
    match kind {
        "busy" => format!("This PC is already mirroring to {name}."),
        "unreachable" => format!("{name} didn't answer. Check it's on and on the same network."),
        "wrong_code" => "That code didn't work. Try again.".into(),
        "rejected" => format!("{name} didn't accept this PC. Try again."),
        "capture_failed" => "Couldn't capture this PC's screen. Try again, or pick another display.".into(),
        _ => format!("Couldn't mirror to {name}."),
    }
}

/// A few words for a failed TV's row; the sentence from `words_for` goes above the list.
pub fn reason_for(kind: &str) -> &'static str {
    match kind {
        "busy" => "Already mirroring",
        "unreachable" => "Didn't answer",
        "wrong_code" => "Code didn't work",
        "rejected" => "Didn't accept this PC",
        "capture_failed" => "Couldn't capture the screen",
        _ => "Couldn't mirror",
    }
}

/// How to run the sender.
#[derive(Debug, Clone)]
pub struct SenderCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Folders put in front of PATH (where the bundled ffmpeg.exe lives).
    pub path_prepend: Vec<PathBuf>,
    /// The sender's log (its stderr), rotated (see rotating_log).
    pub log: Option<PathBuf>,
}

#[derive(Clone)]
enum Pending {
    /// A connect to this target: its reply settles whether that target's session started.
    Connect(String),
    /// A status request: its reply is handled like a pushed state line.
    State,
    /// Anything else: the reply goes back to the caller.
    Reply,
}

struct Proc {
    child: Child,
    stdin: ChildStdin,
}

#[derive(Default)]
struct Inner {
    proc: Option<Proc>,
    generation: u64,
    targets: MirrorTargets,
    next_id: u64,
    pending: HashMap<u64, (Pending, Option<mpsc::Sender<Value>>)>,
    published: MirrorSnapshot,
    publishing: bool,
    /// Each TV's connect request (port, options), sent again after a wrong code.
    connects: HashMap<String, Value>,
    /// From the running sender's hello line; None until it arrives.
    capabilities: Option<SenderCapabilities>,
    hello_waiters: HashMap<u64, mpsc::Sender<SenderCapabilities>>,
}

type OnStatus = Arc<dyn Fn(&MirrorSnapshot) + Send + Sync>;

/// Owns the sender process and one mirroring session per TV. Every status change goes to `on_status`.
#[derive(Clone)]
pub struct Mirror {
    inner: Arc<Mutex<Inner>>,
    on_status: OnStatus,
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
}

const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

impl Mirror {
    pub fn new(on_status: impl Fn(&MirrorSnapshot) + Send + Sync + 'static, now_ms: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Mirror { inner: Arc::default(), on_status: Arc::new(on_status), now_ms: Arc::new(now_ms) }
    }

    pub fn snapshot(&self) -> MirrorSnapshot {
        MirrorSnapshot::of(&self.inner.lock().unwrap().targets)
    }

    /// Starts mirroring to the TV at `target` with the connect `options` object
    /// (docs/control-protocol.md), alongside any TVs already mirroring.
    pub fn start(&self, sender: &SenderCommand, target: &str, port: Option<u16>, name: &str, options: Value) -> Result<MirrorSnapshot, String> {
        self.change(|inner| {
            self.ensure_running(inner, sender)?;
            inner.targets.begin(target, name)?;
            let mut request = json!({ "cmd": "connect", "target": target });
            if let Some(port) = port {
                request["port"] = json!(port);
            }
            if options.as_object().is_some_and(|o| !o.is_empty()) {
                request["options"] = options;
            }
            inner.connects.insert(target.to_string(), request.clone());
            self.write(inner, request, Pending::Connect(target.to_string()), None)?;
            Ok(MirrorSnapshot::of(&inner.targets))
        })
    }

    /// Sends the code a TV shows (or its password). Without `target`, to the one TV asking.
    pub fn submit_code(&self, target: Option<&str>, code: &str) -> Result<MirrorSnapshot, String> {
        self.change(|inner| {
            let Some(target) = inner.targets.asking_for_code(target) else {
                return Err("The TV isn't asking for a code right now.".into());
            };
            let code = code.trim();
            if code.is_empty() {
                return Err("Enter the code shown on the TV.".into());
            }
            if let Some(session) = inner.targets.get_mut(&target) {
                session.code_sent();
            }
            self.write(inner, json!({ "cmd": "connect", "target": target, "pin": code }), Pending::Reply, None)?;
            Ok(MirrorSnapshot::of(&inner.targets))
        })
    }

    /// Removes one TV or all TVs covered by this disconnect, including any that already ended.
    pub fn stop(&self, target: Option<&str>) -> Result<MirrorSnapshot, String> {
        let (generation, epoch, rx) = self.change(|inner| {
            let rx = if inner.proc.is_some() && inner.targets.begin_stop(target) {
                // A pending connect must not settle a later start at the same address.
                inner.pending.retain(|_, (kind, _)| !matches!(kind, Pending::Connect(t) if target.is_none_or(|want| want == t)));
                let (tx, rx) = mpsc::channel();
                let request = match target {
                    Some(t) => json!({ "cmd": "disconnect", "target": t }),
                    None => json!({ "cmd": "disconnect" }),
                };
                self.write(inner, request, Pending::Reply, Some(tx))?;
                Some(rx)
            } else {
                None
            };
            Ok::<_, String>((inner.generation, inner.targets.epoch(), rx))
        })?;
        let failed = rx.is_some_and(|rx| !rx.recv_timeout(REPLY_TIMEOUT).is_ok_and(|reply| reply["ok"] == true));
        self.change(|inner| {
            if failed && inner.generation == generation {
                // Without confirmation the sender may still be streaming.
                Self::kill(inner);
            }
            inner.targets.remove_through(target, epoch);
            inner.connects.retain(|t, _| inner.targets.is_active(t));
            Ok(MirrorSnapshot::of(&inner.targets))
        })
    }

    /// What the sender can do, from its hello line. Starts the sender if needed.
    pub fn capabilities(&self, sender: &SenderCommand) -> Result<SenderCapabilities, String> {
        let (tx, rx) = mpsc::channel();
        let id = self.change(|inner| {
            self.ensure_running(inner, sender)?;
            if let Some(caps) = inner.capabilities {
                let _ = tx.send(caps);
            } else {
                inner.next_id += 1;
                inner.hello_waiters.insert(inner.next_id, tx);
            }
            Ok::<_, String>(inner.next_id)
        })?;
        rx.recv_timeout(REPLY_TIMEOUT).map_err(|_| {
            self.inner.lock().unwrap().hello_waiters.remove(&id);
            "Mirroring didn't start. Try again.".to_string()
        })
    }

    /// The displays this PC can mirror.
    pub fn displays(&self, sender: &SenderCommand) -> Result<Vec<Display>, String> {
        let (tx, rx) = mpsc::channel();
        let id = self.change(|inner| {
            self.ensure_running(inner, sender)?;
            self.write(inner, json!({ "cmd": "displays" }), Pending::Reply, Some(tx))
        })?;
        let reply = rx.recv_timeout(REPLY_TIMEOUT).map_err(|_| {
            self.inner.lock().unwrap().pending.remove(&id);
            "Couldn't list this PC's displays.".to_string()
        })?;
        if reply["ok"] != json!(true) {
            return Err("Couldn't list this PC's displays.".into());
        }
        serde_json::from_value(reply["displays"].clone()).map_err(|_| "Couldn't list this PC's displays.".into())
    }

    /// Stops the sender process (app exit). Closing stdin lets it end streams cleanly first.
    pub fn shutdown(&self) {
        let proc = self.change(Self::detach);
        if let Some(mut proc) = proc {
            drop(proc.stdin);
            for _ in 0..40 {
                if matches!(proc.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            let _ = proc.child.kill();
            let _ = proc.child.wait();
        }
    }

    fn detach(inner: &mut Inner) -> Option<Proc> {
        inner.generation += 1;
        inner.pending.clear();
        inner.hello_waiters.clear();
        inner.capabilities = None;
        inner.connects.clear();
        inner.targets.sender_exited();
        inner.proc.take()
    }

    fn kill(inner: &mut Inner) {
        if let Some(mut proc) = Self::detach(inner) {
            let _ = proc.child.kill();
            let _ = proc.child.wait();
        }
    }

    /// Publish even on an error. A change during the callback leaves the newest snapshot
    /// for this publisher to deliver next, so callbacks can safely call back into Mirror.
    fn change<T>(&self, change: impl FnOnce(&mut Inner) -> T) -> T {
        let mut inner = self.inner.lock().unwrap();
        let result = change(&mut inner);
        while !inner.publishing {
            let snapshot = MirrorSnapshot::of(&inner.targets);
            if inner.published == snapshot {
                break;
            }
            inner.published = snapshot.clone();
            inner.publishing = true;
            drop(inner);
            (self.on_status)(&snapshot);
            inner = self.inner.lock().unwrap();
            inner.publishing = false;
        }
        result
    }

    fn write(&self, inner: &mut Inner, mut request: Value, kind: Pending, reply: Option<mpsc::Sender<Value>>) -> Result<u64, String> {
        inner.next_id += 1;
        let id = inner.next_id;
        request["id"] = json!(id);
        let Some(proc) = inner.proc.as_mut() else { return Err("Mirroring isn't running. Try again.".into()) };
        let line = format!("{request}\n");
        if proc.stdin.write_all(line.as_bytes()).and_then(|_| proc.stdin.flush()).is_err() {
            Self::kill(inner);
            return Err("Mirroring stopped unexpectedly. Try again.".into());
        }
        inner.pending.insert(id, (kind, reply));
        Ok(id)
    }

    fn ensure_running(&self, inner: &mut Inner, sender: &SenderCommand) -> Result<(), String> {
        if let Some(proc) = inner.proc.as_mut() {
            if matches!(proc.child.try_wait(), Ok(None)) {
                return Ok(());
            }
            Self::kill(inner);
        }
        let mut c = Command::new(&sender.program);
        let log = sender.log.as_deref().and_then(crate::rotating_log::shared);
        c.args(&sender.args).stdin(Stdio::piped()).stdout(Stdio::piped());
        c.stderr(if log.is_some() { Stdio::piped() } else { Stdio::null() });
        if !sender.path_prepend.is_empty() {
            let rest = std::env::var_os("PATH").unwrap_or_default();
            let paths = sender.path_prepend.iter().cloned().chain(std::env::split_paths(&rest));
            if let Ok(path) = std::env::join_paths(paths) {
                c.env("PATH", path);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = c.spawn().map_err(|_| "Mirroring isn't installed. Reinstall open-airplay.".to_string())?;
        crate::process_guard::tie_to_app(&child);
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        if let (Some(stderr), Some(log)) = (child.stderr.take(), log) {
            crate::rotating_log::copy_lines(stderr, log);
        }
        inner.generation += 1;
        let generation = inner.generation;
        inner.proc = Some(Proc { child, stdin });
        inner.capabilities = None;
        let this = self.clone();
        thread::spawn(move || this.read_lines(stdout, generation));
        Ok(())
    }

    /// Runs on the sender's reader thread: handles lines in the order the sender wrote them.
    fn read_lines(&self, stdout: std::process::ChildStdout, generation: u64) {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            if !self.change(|inner| {
                if inner.generation != generation {
                    return false;
                }
                self.handle(inner, message);
                true
            }) {
                return;
            }
        }
        self.change(|inner| {
            if inner.generation == generation {
                Self::kill(inner);
            }
        });
    }

    fn handle(&self, inner: &mut Inner, message: Value) {
        let state_line = match message["type"].as_str() {
            Some("hello") => {
                // Older senders announce no capabilities: nothing optional.
                let caps: SenderCapabilities = serde_json::from_value(message["capabilities"].clone()).unwrap_or_default();
                inner.capabilities = Some(caps);
                for (_, waiter) in inner.hello_waiters.drain() {
                    let _ = waiter.send(caps);
                }
                false
            }
            Some("state") => true,
            Some("response") => {
                let id = message["id"].as_u64().unwrap_or(0);
                match inner.pending.remove(&id) {
                    Some((Pending::Connect(target), _)) => {
                        let ok = message["ok"] == json!(true);
                        inner.targets.connect_replied(&target, ok, message["error_kind"].as_str().unwrap_or(""));
                        if ok {
                            // A connect that fails before the next state line would otherwise go unseen.
                            if self.write(inner, json!({ "cmd": "status" }), Pending::State, None).is_err() {
                                return;
                            }
                        }
                        false
                    }
                    Some((Pending::State, _)) => message["ok"] == true,
                    Some((Pending::Reply, reply)) => {
                        if let Some(reply) = reply {
                            let _ = reply.send(message.clone());
                        }
                        false
                    }
                    None => false,
                }
            }
            _ => false,
        };
        if state_line {
            let Ok(state) = serde_json::from_value::<SenderState>(message) else { return };
            if state.state != "idle" && state.streams.is_empty() {
                return;
            }
            for target in inner.targets.on_state(&state, (self.now_ms)()) {
                if let Some(session) = inner.targets.get_mut(&target) {
                    session.reconnecting();
                }
                let request = inner.connects.get(&target).cloned().unwrap_or_else(|| json!({ "cmd": "connect", "target": target }));
                if self.write(inner, request, Pending::Connect(target), None).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(state: &str, error: Option<(&str, &str)>, streams: &[(&str, &str, &str)]) -> SenderState {
        SenderState {
            state: state.into(),
            errors: error
                .map(|(target, kind)| vec![SenderError { target: target.into(), kind: kind.into(), message: "detail".into() }])
                .unwrap_or_default(),
            streams: streams
                .iter()
                .map(|(ip, st, kind)| SenderStream { device: "Den TV".into(), device_ip: (*ip).into(), state: (*st).into(), credential_kind: (*kind).into(), ..Default::default() })
                .collect(),
        }
    }

    const TV: &str = "192.168.1.20";

    fn started() -> MirrorSession {
        let mut s = MirrorSession::default();
        s.begin(TV, "Living Room");
        s.connect_replied(true, "");
        s
    }

    #[test]
    fn a_session_connects_asks_for_the_code_then_mirrors() {
        let mut s = started();
        assert_eq!(s.status().phase, MirrorPhase::Connecting);
        s.on_state(&line("pin_required", None, &[(TV, "pin_required", "pin")]), 1);
        assert_eq!((s.status().phase, s.status().credential.as_deref()), (MirrorPhase::Code, Some("pin")));
        s.code_sent();
        s.on_state(&line("streaming", None, &[(TV, "streaming", "")]), 42);
        let st = s.status();
        assert_eq!((st.phase, st.since_ms, st.device.as_deref()), (MirrorPhase::Mirroring, Some(42), Some("Living Room")));
    }

    #[test]
    fn sound_that_fails_while_video_goes_on_is_flagged_on_that_tv() {
        let mut s = started();
        s.on_state(&line("streaming", None, &[(TV, "streaming", "")]), 1);
        assert!(!s.status().no_sound);
        let mut failed = line("streaming", None, &[(TV, "streaming", "")]);
        failed.streams[0].audio_error = "this PC's sound couldn't be captured: no output device".into();
        s.on_state(&failed, 2);
        assert_eq!((s.status().phase, s.status().no_sound), (MirrorPhase::Mirroring, true));
        assert_eq!(s.status().message, None, "the raw error stays in the log");
    }

    #[test]
    fn a_wrong_code_asks_again_with_a_plain_message() {
        let mut s = started();
        s.on_state(&line("pin_required", None, &[(TV, "pin_required", "pin")]), 1);
        s.code_sent();
        let next = s.on_state(&line("idle", Some((TV, "wrong_code")), &[]), 2);
        assert_eq!(next, FollowUp::Reconnect);
        assert_eq!(s.status().phase, MirrorPhase::Connecting);
        assert_eq!(s.status().message.as_deref(), Some("That code didn't work. Enter the new code shown on Living Room."));
        // The new connect's own reply, then the TV's new prompt: the message stays until video starts.
        s.connect_replied(true, "");
        s.on_state(&line("pin_required", None, &[(TV, "pin_required", "pin")]), 3);
        assert_eq!(s.status().phase, MirrorPhase::Code);
        assert!(s.status().message.is_some());
        s.code_sent();
        s.on_state(&line("streaming", None, &[(TV, "streaming", "")]), 4);
        assert_eq!(s.status().message, None);
    }

    #[test]
    fn an_unreachable_tv_is_an_error_in_plain_words() {
        let mut s = started();
        s.on_state(&line("idle", Some((TV, "unreachable")), &[]), 1);
        assert_eq!(s.status().phase, MirrorPhase::Error);
        assert_eq!(s.status().message.as_deref(), Some("Living Room didn't answer. Check it's on and on the same network."));
    }

    #[test]
    fn a_stale_idle_line_before_the_connect_reply_is_ignored() {
        let mut s = MirrorSession::default();
        s.begin(TV, "Living Room");
        s.on_state(&line("idle", Some((TV, "unreachable")), &[]), 1);
        assert_eq!(s.status().phase, MirrorPhase::Connecting);
    }

    #[test]
    fn another_targets_error_is_not_ours() {
        let mut s = started();
        s.on_state(&line("connecting", None, &[(TV, "connecting", "")]), 1);
        s.on_state(&line("idle", Some(("10.0.0.9", "unreachable")), &[(TV, "connecting", "")]), 2);
        assert_eq!(s.status().phase, MirrorPhase::Connecting);
    }

    #[test]
    fn a_failed_tv_says_why_in_a_few_words_for_its_row() {
        let mut s = started();
        s.on_state(&line("idle", Some((TV, "unreachable")), &[]), 1);
        assert_eq!(s.status().reason.as_deref(), Some("Didn't answer"));
        let mut s = started();
        s.connect_replied(false, "rejected");
        assert_eq!(s.status().reason.as_deref(), Some("Didn't accept this PC"));
        let mut s = started();
        s.sender_exited();
        assert_eq!(s.status().reason.as_deref(), Some("Stopped unexpectedly"));
        s.begin(TV, "Living Room");
        assert_eq!(s.status().reason, None, "a retry clears it");
        for kind in ["busy", "unreachable", "wrong_code", "rejected", "capture_failed", "failed", "something_new"] {
            let words = reason_for(kind);
            assert!(!words.is_empty() && !words.ends_with('.') && !words.contains('_'), "{kind}: {words}");
        }
    }

    #[test]
    fn sending_means_some_tv_is_connecting_asking_or_mirroring() {
        let with = |phases: &[MirrorPhase]| MirrorSnapshot { targets: phases.iter().map(|&phase| MirrorStatus { phase, ..Default::default() }).collect() };
        assert!(!with(&[]).is_sending());
        assert!(!with(&[MirrorPhase::Error, MirrorPhase::Idle]).is_sending(), "only notes left");
        assert!(with(&[MirrorPhase::Error, MirrorPhase::Code]).is_sending());
        assert!(with(&[MirrorPhase::Connecting]).is_sending());
        assert!(with(&[MirrorPhase::Idle, MirrorPhase::Mirroring]).is_sending());
    }

    #[test]
    fn a_tv_that_ends_the_session_leaves_a_note() {
        let mut s = started();
        s.on_state(&line("streaming", None, &[(TV, "streaming", "")]), 1);
        s.on_state(&line("idle", None, &[]), 2);
        assert_eq!(s.status().phase, MirrorPhase::Idle);
        assert_eq!(s.status().message.as_deref(), Some("Mirroring to Living Room ended."));
        assert_eq!(s.status().target.as_deref(), Some(TV), "an ended session stays listed with its note");
        assert!(!s.is_active());
    }

    #[test]
    fn stop_returns_to_idle_and_a_crash_is_an_error() {
        let mut s = started();
        s.stopped();
        assert_eq!(*s.status(), MirrorStatus::default());
        let mut s = started();
        s.sender_exited();
        assert_eq!(s.status().phase, MirrorPhase::Error);
        assert_eq!(s.status().message.as_deref(), Some("Mirroring stopped unexpectedly. Try again."));
    }

    #[test]
    fn a_tv_that_stops_the_stream_says_it_ended() {
        let mut s = started();
        s.on_state(&line("streaming", None, &[(TV, "streaming", "")]), 1);
        s.on_state(&line("idle", Some((TV, "ended")), &[]), 2);
        assert_eq!((s.status().phase, s.status().message.as_deref()), (MirrorPhase::Idle, Some("Mirroring to Living Room ended.")));
    }

    #[test]
    fn every_error_kind_has_plain_words() {
        for kind in ["busy", "unreachable", "wrong_code", "rejected", "capture_failed", "ended", "failed", "something_new"] {
            let words = words_for(kind, "Den");
            assert!(words.ends_with('.') && !words.contains('_'), "{kind}: {words}");
        }
    }

    // --- the controller against a fake sender ---

    /// A stand-in for `open-airplay-sender -stdio`: code 1111 is right, anything else is wrong.
    const FAKE_SENDER: &str = r#"
import json, sys
def out(o): print(json.dumps(o), flush=True)
mode = sys.argv[1] if len(sys.argv) > 1 else ""
if mode == "silent":
    for raw in sys.stdin: pass
    sys.exit()
disconnect = None
waiting = None
after_stop = []
tvs = {}    # target -> "pin_required" | "streaming"
errs = {}   # target -> kind
first = {}  # target -> (port, options) of its first connect
sent = []   # the options of every connect (not code) request
def status():
    streams = [dict(device="Den TV", device_ip=t, state=st, credential_kind="pin" if st == "pin_required" else "") for t, st in sorted(tvs.items())]
    errors = [dict(target=t, kind=k, message="detail") for t, k in sorted(errs.items())]
    agg = "pin_required" if "pin_required" in tvs.values() else "streaming" if tvs else "idle"
    return dict(ok=True, state=agg, streams=streams, errors=errors)
def state(): out(dict(type="state", **status()))
def reply(rid, **extra): out(dict(type="response", id=rid, **{**status(), **extra}))
out(dict(type="hello", protocol=1, capabilities=dict(audio=True)))
state()
for raw in sys.stdin:
    req = json.loads(raw); rid = req.get("id"); cmd = req["cmd"]; tv = req.get("target")
    if cmd == "connect" and disconnect: after_stop.append(tv)
    if cmd == "connect" and req.get("pin"):
        if mode == "delay":
            reply(rid); errs[tv] = "wrong_code"; continue
        reply(rid)
        if req["pin"] == "1111":
            tvs[tv] = "streaming"
        else:
            tvs.pop(tv, None); errs[tv] = "wrong_code"
        state()
    elif cmd == "connect":
        sent.append(req.get("options"))
        if tv in tvs:
            reply(rid, ok=False, error_kind="busy"); continue
        # Like a real sender: a retry on another port or display reaches nothing useful.
        asked = (req.get("port"), req.get("options"))
        if first.setdefault(tv, asked) != asked:
            reply(rid); errs[tv] = "unreachable"; state(); continue
        errs.pop(tv, None); tvs[tv] = "pin_required"
        if mode == "broken":
            import os, time
            os.close(0)
            reply(rid)
            time.sleep(30)
        reply(rid); state()
        if disconnect: reply(disconnect)
    elif cmd == "status":
        if mode == "bad-status":
            reply(rid, streams="invalid")
        elif mode == "failed-status":
            reply(rid, ok=False, state="idle", streams=[])
        else: reply(rid)
    elif cmd == "disconnect":
        if mode == "refuse":
            reply(rid, ok=False); continue
        if mode == "malformed":
            out(dict(type="response", id=rid, ok="true")); continue
        if mode == "delay":
            disconnect = rid
            for t in errs: tvs.pop(t, None)
            state()
            if waiting: reply(waiting)
        if tv: tvs.pop(tv, None)
        else: tvs.clear()
        if mode == "delay": continue
        reply(rid); state()
    elif cmd == "displays":
        reply(rid, displays=[
            dict(index=0, name="\\\\.\\DISPLAY1", x=0, y=0, width=2560, height=1440, primary=True),
            dict(index=1, name="\\\\.\\DISPLAY2", x=2560, y=0, width=1920, height=1080, primary=False)])
    elif cmd == "wait_disconnect":
        if disconnect: reply(rid)
        else: waiting = rid
    elif cmd == "sent_options":
        reply(rid, options=sent, after_stop=after_stop)
    elif cmd == "crash":
        sys.exit(3)
"#;

    fn fake_sender(name: &str) -> SenderCommand {
        let script = std::env::temp_dir().join(format!("oap-fake-mirror-{name}-{}.py", std::process::id()));
        std::fs::write(&script, FAKE_SENDER).unwrap();
        SenderCommand {
            program: PathBuf::from(if cfg!(windows) { "python" } else { "python3" }),
            args: vec!["-u".into(), script.display().to_string()],
            path_prepend: vec![],
            log: None,
        }
    }

    type Statuses = Vec<MirrorStatus>;

    fn watched() -> (Mirror, mpsc::Receiver<Statuses>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        (Mirror::new(move |s: &MirrorSnapshot| drop(tx.lock().unwrap().send(s.targets.clone())), || 7), rx)
    }

    fn wait_for(rx: &mpsc::Receiver<Statuses>, what: &str, pred: impl Fn(&Statuses) -> bool) -> Statuses {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            if let Ok(s) = rx.recv_timeout(left) {
                if pred(&s) {
                    return s;
                }
            }
        }
        panic!("timed out waiting for {what}");
    }

    fn of<'a>(list: &'a Statuses, target: &str) -> Option<&'a MirrorStatus> {
        list.iter().find(|s| s.target.as_deref() == Some(target))
    }

    fn phase(list: &Statuses, target: &str) -> Option<MirrorPhase> {
        of(list, target).map(|s| s.phase)
    }

    fn sender_mode(mode: &str) -> SenderCommand {
        let mut sender = fake_sender(mode);
        sender.args.push(mode.into());
        sender
    }

    fn ask_sender(mirror: &Mirror, cmd: &str) -> Value {
        let (tx, reply) = mpsc::channel();
        mirror.change(|inner| mirror.write(inner, json!({ "cmd": cmd }), Pending::Reply, Some(tx))).unwrap();
        reply.recv_timeout(REPLY_TIMEOUT).unwrap()
    }

    #[test]
    fn stop_all_leaves_a_tv_added_before_the_reply() {
        let sender = sender_mode("delay");
        let (mirror, rx) = watched();
        mirror.start(&sender, TV, None, "Den", json!({})).unwrap();
        wait_for(&rx, "code", |s| phase(s, TV) == Some(MirrorPhase::Code));
        let stopping = mirror.clone();
        let stop = thread::spawn(move || stopping.stop(None).unwrap());
        ask_sender(&mirror, "wait_disconnect");
        mirror.start(&sender, "office", None, "Office", json!({})).unwrap();
        let left = stop.join().unwrap().targets;
        assert_eq!((phase(&left, TV), phase(&left, "office")), (None, Some(MirrorPhase::Code)));
        mirror.shutdown();
    }

    #[test]
    fn only_an_explicit_start_can_connect_while_stop_waits_for_confirmation() {
        let mut sender = fake_sender("stop-codes");
        sender.args.push("delay".into());
        let (mirror, rx) = watched();
        mirror.start(&sender, TV, None, "Den", json!({})).unwrap();
        mirror.start(&sender, "office", None, "Office", json!({})).unwrap();
        wait_for(&rx, "both prompts", |s| phase(s, TV) == Some(MirrorPhase::Code) && phase(s, "office") == Some(MirrorPhase::Code));
        // The sender reports this wrong code only once it receives the disconnect.
        mirror.submit_code(Some("office"), "0000").unwrap();
        let stopping = mirror.clone();
        let stop = thread::spawn(move || stopping.stop(None).unwrap());
        ask_sender(&mirror, "wait_disconnect");
        let code = mirror.submit_code(Some(TV), "1111");
        let sent = ask_sender(&mirror, "sent_options");
        assert_eq!(sent["after_stop"], json!([]));
        assert!(code.is_err());
        mirror.start(&sender, TV, None, "Den", json!({})).unwrap();
        let left = stop.join().unwrap().targets;
        assert_eq!((phase(&left, TV), phase(&left, "office")), (Some(MirrorPhase::Code), None));
        assert_eq!(ask_sender(&mirror, "sent_options")["after_stop"], json!([TV]));
        mirror.shutdown();
    }

    #[test]
    fn unconfirmed_disconnect_ends_the_sender_and_other_streams() {
        for mode in ["refuse", "malformed"] {
            let sender = sender_mode(mode);
            let (mirror, rx) = watched();
            mirror.start(&sender, TV, None, "Den", json!({})).unwrap();
            mirror.start(&sender, "office", None, "Office", json!({})).unwrap();
            wait_for(&rx, "both codes", |s| phase(s, "office") == Some(MirrorPhase::Code));
            let left = mirror.stop(Some(TV)).unwrap().targets;
            assert_eq!(phase(&left, "office"), Some(MirrorPhase::Error));
            assert!(mirror.inner.lock().unwrap().proc.is_none());
        }
    }

    #[test]
    fn invalid_status_replies_leave_the_prompt_intact() {
        for mode in ["bad-status", "failed-status"] {
            let sender = sender_mode(mode);
            let (mirror, rx) = watched();
            mirror.start(&sender, TV, None, "Den", json!({})).unwrap();
            wait_for(&rx, "code", |s| phase(s, TV) == Some(MirrorPhase::Code));
            mirror.displays(&sender).unwrap(); // ordered after the status reply
            assert_eq!(phase(&mirror.snapshot().targets, TV), Some(MirrorPhase::Code));
            mirror.shutdown();
        }
    }

    #[test]
    fn a_failed_status_write_publishes_the_failure_and_allows_a_retry() {
        let (mirror, rx) = watched();
        mirror.start(&sender_mode("broken"), TV, None, "Den", json!({})).unwrap();
        wait_for(&rx, "failure", |s| phase(s, TV) == Some(MirrorPhase::Error));
        mirror.start(&fake_sender("retry"), TV, None, "Den", json!({})).unwrap();
        wait_for(&rx, "code", |s| phase(s, TV) == Some(MirrorPhase::Code));
        mirror.shutdown();
        wait_for(&rx, "shutdown", |s| phase(s, TV) == Some(MirrorPhase::Error));
    }

    #[test]
    fn replacing_a_dead_sender_before_its_reader_sees_eof_fails_the_old_session() {
        let (ready, code) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let mirror = Mirror::new(move |s| {
            if phase(&s.targets, TV) == Some(MirrorPhase::Code) {
                ready.send(()).unwrap();
                let _ = wait.lock().unwrap().recv_timeout(REPLY_TIMEOUT);
            }
        }, || 7);
        let sender = fake_sender("replace");
        mirror.start(&sender, TV, None, "Den", json!({})).unwrap();
        code.recv_timeout(REPLY_TIMEOUT).unwrap();
        {
            let mut inner = mirror.inner.lock().unwrap();
            let child = &mut inner.proc.as_mut().unwrap().child;
            child.kill().unwrap();
            child.wait().unwrap();
        }
        mirror.displays(&sender).unwrap();
        assert_eq!(phase(&mirror.snapshot().targets, TV), Some(MirrorPhase::Error));
        drop(release);
        mirror.shutdown();
    }

    #[test]
    fn callbacks_can_read_the_snapshot() {
        let owner = Arc::new(std::sync::OnceLock::<Mirror>::new());
        let weak = Arc::downgrade(&owner);
        let (tx, rx) = mpsc::channel();
        let mirror = owner.get_or_init(|| Mirror::new(move |_| {
            let _ = tx.send(weak.upgrade().unwrap().get().unwrap().snapshot());
        }, || 7));
        let starting = mirror.clone();
        thread::spawn(move || starting.start(&fake_sender("reenter"), TV, None, "Den", json!({})).unwrap());
        assert!(rx.recv_timeout(REPLY_TIMEOUT).unwrap().is_sending());
        mirror.shutdown();
    }

    #[test]
    fn unanswered_requests_release_their_waiters() {
        let sender = sender_mode("silent");
        let (mirror, _) = watched();
        thread::scope(|scope| {
            scope.spawn(|| assert!(mirror.capabilities(&sender).is_err()));
            assert!(mirror.displays(&sender).is_err());
        });
        let inner = mirror.inner.lock().unwrap();
        assert!(inner.hello_waiters.is_empty() && inner.pending.is_empty());
        drop(inner);
        mirror.shutdown();
    }

    #[test]
    fn pairs_with_a_code_retries_a_wrong_one_and_stops() {
        let sender = fake_sender("pair");
        let (mirror, rx) = watched();
        mirror.start(&sender, "127.0.0.1", Some(7000), "Den TV", json!({"display": 1})).unwrap();
        wait_for(&rx, "code prompt", |s| phase(s, "127.0.0.1") == Some(MirrorPhase::Code));
        mirror.submit_code(Some("127.0.0.1"), "0000").unwrap();
        let retry = wait_for(&rx, "second prompt", |s| of(s, "127.0.0.1").is_some_and(|t| t.phase == MirrorPhase::Code && t.message.is_some()));
        assert_eq!(of(&retry, "127.0.0.1").unwrap().message.as_deref(), Some("That code didn't work. Enter the new code shown on Den TV."));
        mirror.submit_code(Some("127.0.0.1"), "1111").unwrap();
        let live = wait_for(&rx, "mirroring", |s| phase(s, "127.0.0.1") == Some(MirrorPhase::Mirroring));
        assert_eq!(of(&live, "127.0.0.1").unwrap().since_ms, Some(7));
        assert_eq!(mirror.start(&sender, "127.0.0.1", None, "Den TV", json!({})).unwrap_err(), "Already mirroring to Den TV.");
        assert_eq!(mirror.stop(None).unwrap(), MirrorSnapshot::default());
        mirror.shutdown();
    }

    #[test]
    fn adds_a_second_tv_to_a_running_mirror_removes_one_and_stops_all() {
        let sender = fake_sender("multi");
        let (mirror, rx) = watched();
        let (a, b) = ("127.0.0.1", "127.0.0.2");
        mirror.start(&sender, a, None, "Living Room", json!({})).unwrap();
        wait_for(&rx, "A's code", |s| phase(s, a) == Some(MirrorPhase::Code));
        mirror.submit_code(Some(a), "1111").unwrap();
        wait_for(&rx, "A live", |s| phase(s, a) == Some(MirrorPhase::Mirroring));

        mirror.start(&sender, b, None, "Bedroom", json!({})).unwrap();
        let both = wait_for(&rx, "B's code", |s| phase(s, b) == Some(MirrorPhase::Code));
        assert_eq!(phase(&both, a), Some(MirrorPhase::Mirroring), "adding B leaves A mirroring");
        assert_eq!(both.iter().map(|s| s.target.clone().unwrap()).collect::<Vec<_>>(), vec![a, b], "in the order added");
        mirror.submit_code(Some(b), "1111").unwrap();
        wait_for(&rx, "both live", |s| phase(s, a) == Some(MirrorPhase::Mirroring) && phase(s, b) == Some(MirrorPhase::Mirroring));

        let left = mirror.stop(Some(a)).unwrap().targets;
        assert_eq!((phase(&left, a), phase(&left, b)), (None, Some(MirrorPhase::Mirroring)));
        // The sender's next lines don't bring A back or touch B.
        mirror.start(&sender, "127.0.0.3", None, "Office", json!({})).unwrap();
        let after = wait_for(&rx, "C's code", |s| phase(s, "127.0.0.3") == Some(MirrorPhase::Code));
        assert_eq!((phase(&after, a), phase(&after, b)), (None, Some(MirrorPhase::Mirroring)));

        assert_eq!(mirror.stop(None).unwrap(), MirrorSnapshot::default());
        mirror.shutdown();
    }

    #[test]
    fn removing_a_tv_that_already_failed_needs_no_sender() {
        let (mirror, rx) = watched();
        let sender = fake_sender("remove-failed");
        mirror.start(&sender, "127.0.0.1", None, "Den TV", json!({})).unwrap();
        wait_for(&rx, "code prompt", |s| phase(s, "127.0.0.1") == Some(MirrorPhase::Code));
        let mut inner = mirror.inner.lock().unwrap();
        mirror.write(&mut inner, json!({ "cmd": "crash" }), Pending::Reply, None).unwrap();
        drop(inner);
        wait_for(&rx, "error", |s| phase(s, "127.0.0.1") == Some(MirrorPhase::Error));
        assert_eq!(mirror.stop(Some("127.0.0.1")).unwrap(), MirrorSnapshot::default());
    }

    #[test]
    fn the_options_go_with_the_connect_and_its_retry_for_a_new_code() {
        let sender = fake_sender("options");
        let (mirror, rx) = watched();
        let options = json!({"display": 1, "fps": 30, "audio": false});
        mirror.start(&sender, "127.0.0.1", Some(7000), "Den TV", options.clone()).unwrap();
        wait_for(&rx, "code prompt", |s| phase(s, "127.0.0.1") == Some(MirrorPhase::Code));
        mirror.submit_code(Some("127.0.0.1"), "0000").unwrap();
        wait_for(&rx, "second prompt", |s| of(s, "127.0.0.1").is_some_and(|t| t.phase == MirrorPhase::Code && t.message.is_some()));
        assert_eq!(ask_sender(&mirror, "sent_options")["options"], json!([options, options]));
        mirror.shutdown();
    }

    #[test]
    fn reads_what_the_sender_can_do_from_its_hello() {
        let (mirror, _rx) = watched();
        assert_eq!(mirror.capabilities(&fake_sender("caps")).unwrap(), SenderCapabilities { audio: true });
        mirror.shutdown();
    }

    #[test]
    fn lists_displays() {
        let (mirror, _rx) = watched();
        let displays = mirror.displays(&fake_sender("displays")).unwrap();
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[1], Display { index: 1, name: r"\\.\DISPLAY2".into(), width: 1920, height: 1080, primary: false });
        mirror.shutdown();
    }

    #[test]
    fn a_sender_crash_mid_session_is_reported() {
        let sender = fake_sender("crash");
        let (mirror, rx) = watched();
        mirror.start(&sender, "127.0.0.1", None, "Den TV", json!({})).unwrap();
        wait_for(&rx, "code prompt", |s| phase(s, "127.0.0.1") == Some(MirrorPhase::Code));
        let mut inner = mirror.inner.lock().unwrap();
        mirror.write(&mut inner, json!({ "cmd": "crash" }), Pending::Reply, None).unwrap();
        drop(inner);
        let crashed = wait_for(&rx, "error", |s| phase(s, "127.0.0.1") == Some(MirrorPhase::Error));
        assert_eq!(of(&crashed, "127.0.0.1").unwrap().message.as_deref(), Some("Mirroring stopped unexpectedly. Try again."));
    }

    #[test]
    fn a_missing_sender_says_to_reinstall() {
        let (mirror, _rx) = watched();
        let missing = SenderCommand { program: "Z:/nope/open-airplay-sender.exe".into(), args: vec![], path_prepend: vec![], log: None };
        assert_eq!(mirror.start(&missing, TV, None, "Den", json!({})).unwrap_err(), "Mirroring isn't installed. Reinstall open-airplay.");
        assert_eq!(mirror.snapshot(), MirrorSnapshot::default());
    }
}
