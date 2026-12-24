//! `hold-watch`: the hold keys of Claude Desktop's Quick write ("Dictate
//! anywhere") on a KDE Plasma Wayland session, read through XWayland.
//!
//! KWin forwards modifier keys to XWayland whatever has focus (`kwinrc`
//! `[Xwayland] XwaylandEavesdrops`), so XInput2 raw events show the press and
//! the release of a bare Ctrl, Shift or Alt, left and right. The caller is
//! `kwin-portal-bridge quick-write`; a real X11 session does not use this.
//!
//! JSON lines ([`proto`]). stdin: `set-keys`, `quit`. stdout: `ready` (or
//! `unavailable`), then `hold`, `stray`, `error` and the responses. Ends on
//! stdin EOF, `quit`, or when the X server goes away.
//!
//! The caller can have a hold key of its own (a function key that KWin takes
//! for it, which no X client sees). `{"op":"taken","on":true}`, sent while that
//! key is down and never answered, stops every hold here and turns each press of
//! another key into `{"ev":"other"}`, without saying which key, until `on` is
//! false.
//!
//! LISTEN ONLY. A client that sends input to XWayland (XTEST) makes KWin open
//! its "Remote control" dialog and comes back as a real key. The X side is
//! [`x`], which can call nothing but the requests it imports by name; the
//! `x_side_is_listen_only` test pins that list.

// Copies of wlroots-bridge's modules, whole: this watcher uses a part of them.
#[allow(dead_code)]
pub mod hold;
#[allow(dead_code)]
pub mod proto;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use self::hold::{Combo, Do, HoldKey, HoldMachine, KeyEvent, Roles, parse_combo};
use self::proto::{Event, Request, Role};

/// How often held keys are compared with the server's own key state.
const CHECK: Duration = Duration::from_millis(1000);

/// What the X connection thread saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Down(u8),
    Up(u8),
    Button,
}

/// The X side: raw events and the key state, nothing else.
///
/// Requests are free functions imported by name. The `ConnectionExt` traits
/// (which carry every request of the protocol, the ones that make input
/// included) are never in scope here.
mod x {
    use anyhow::{Context, Result, anyhow, bail};
    use x11rb::connection::{Connection as _, RequestConnection as _};
    use x11rb::protocol::Event;
    use x11rb::protocol::xinput::{
        EventMask, KeyEventFlags, X11_EXTENSION_NAME, XIEventMask, xi_query_version,
        xi_select_events,
    };
    use x11rb::protocol::xproto::query_keymap;
    use x11rb::rust_connection::RustConnection;

    use super::Edge;

    /// Masters only: with every device each key would come twice.
    const ALL_MASTER_DEVICES: u16 = 1;
    /// From 2.1 on raw events are delivered during other clients' grabs.
    const XI_MIN: (u16, u16) = (2, 1);

    pub struct Watch {
        conn: RustConnection,
    }

    impl Watch {
        pub fn connect() -> Result<Self> {
            let (conn, screen) = x11rb::connect(None)
                .context("failed to connect to the X server (is $DISPLAY set?)")?;
            let root = conn
                .setup()
                .roots
                .get(screen)
                .ok_or_else(|| anyhow!("X server reported no screen at index {screen}"))?
                .root;
            if conn.extension_information(X11_EXTENSION_NAME)?.is_none() {
                bail!("the X server has no XInput extension");
            }
            let v = xi_query_version(&conn, 2, 2)?
                .reply()
                .context("failed to read the XInput version")?;
            if (v.major_version, v.minor_version) < XI_MIN {
                bail!("XInput {}.{} is too old", v.major_version, v.minor_version);
            }
            let mask = XIEventMask::RAW_KEY_PRESS
                | XIEventMask::RAW_KEY_RELEASE
                | XIEventMask::RAW_BUTTON_PRESS;
            xi_select_events(
                &conn,
                root,
                &[EventMask {
                    deviceid: ALL_MASTER_DEVICES,
                    mask: vec![mask],
                }],
            )?
            .check()
            .context("the X server refused the XInput2 event selection")?;
            Ok(Self { conn })
        }

        pub fn xwayland(&self) -> bool {
            matches!(self.conn.extension_information("XWAYLAND"), Ok(Some(_)))
        }

        /// Blocks. `Err`: the server is gone.
        pub fn next(&self) -> Result<Edge> {
            loop {
                match self.conn.wait_for_event()? {
                    Event::XinputRawKeyPress(e)
                        if e.flags & KeyEventFlags::KEY_REPEAT != KeyEventFlags::KEY_REPEAT =>
                    {
                        return Ok(Edge::Down(u8::try_from(e.detail).unwrap_or(0)));
                    }
                    Event::XinputRawKeyRelease(e) => {
                        return Ok(Edge::Up(u8::try_from(e.detail).unwrap_or(0)));
                    }
                    // 4 to 7 are the wheel.
                    Event::XinputRawButtonPress(e) if !(4..=7).contains(&e.detail) => {
                        return Ok(Edge::Button);
                    }
                    _ => {}
                }
            }
        }

        /// The keys that are down, one bit per key code.
        pub fn keys_down(&self) -> Result<[u8; 32]> {
            Ok(query_keymap(&self.conn)?.reply()?.keys)
        }
    }
}

// ------------------------------------------------------------- pure parts

fn is_down(map: &[u8; 32], code: u8) -> bool {
    map[usize::from(code / 8)] & (1 << (code % 8)) != 0
}

/// Turns single key edges into what [`HoldMachine`] expects.
struct Tracker {
    machine: HoldMachine,
    roles: Roles,
    /// The assigned hold keys.
    keys: std::collections::BTreeSet<HoldKey>,
    /// Assigned hold keys that are down, in press order.
    down: Vec<HoldKey>,
    /// The keys whose release ends the current press.
    combo: Combo,
    /// Edges handled so far.
    edges: u64,
    /// Another hold key still joins the current press: no hold has started
    /// and no other key was pressed.
    open: bool,
    /// The caller's own hold key is down.
    taken: bool,
}

impl Tracker {
    fn new() -> Self {
        Self {
            // Raw events go on after a stray key: the real release is seen.
            machine: HoldMachine::new(true),
            roles: Roles::default(),
            keys: Default::default(),
            down: Vec::new(),
            combo: Combo::new(),
            open: false,
            edges: 0,
            taken: false,
        }
    }

    fn set_roles(&mut self, roles: Roles) -> Vec<Do> {
        // The same keys again: a running hold goes on.
        if roles == self.roles {
            return Vec::new();
        }
        self.roles = roles.clone();
        self.keys = roles.keys();
        self.down.clear();
        self.combo.clear();
        self.machine.set_roles(roles)
    }

    /// The caller's own hold key went down or up. Keys that are down by now
    /// start nothing any more.
    fn set_taken(&mut self, on: bool, now: Instant) -> Vec<Do> {
        self.taken = on;
        self.other(now, on && !self.down.is_empty())
    }

    /// An edge for the caller's own hold: is it another key?
    fn is_other(&self, e: Edge) -> bool {
        let known = |code| HoldKey::from_code(code).is_some_and(|k| self.down.contains(&k));
        self.taken
            && match e {
                Edge::Down(code) => !known(code),
                Edge::Button => true,
                Edge::Up(_) => false,
            }
    }

    fn edge(&mut self, e: Edge, now: Instant) -> Vec<Do> {
        self.edges += 1;
        match e {
            Edge::Down(code) if self.taken => {
                // Only remembered: it must come up again before it can hold.
                let key = HoldKey::from_code(code).filter(|k| self.keys.contains(k));
                if let Some(key) = key.filter(|k| !self.down.contains(k)) {
                    self.down.push(key);
                }
                self.open = false;
                Vec::new()
            }
            Edge::Down(code) => {
                let key = HoldKey::from_code(code).filter(|k| self.keys.contains(k));
                let Some(key) = key else {
                    return self.other(now, !self.down.is_empty());
                };
                if self.down.contains(&key) {
                    return Vec::new();
                }
                let first = self.down.first().copied();
                let second = self.down.len() == 1;
                self.down.push(key);
                match first {
                    None => {
                        self.combo = Combo::from([key]);
                        self.open = true;
                        self.machine.event(KeyEvent::Press { key, with: None }, now)
                    }
                    Some(first) if second => {
                        let ev = KeyEvent::Press {
                            key,
                            with: Some(first),
                        };
                        let out = self.machine.event(ev, now);
                        let out = self.seen(out);
                        // Into a running hold it was only a stray key.
                        if self.open {
                            self.combo.insert(key);
                        }
                        out
                    }
                    Some(_) => self.other(now, true),
                }
            }
            Edge::Up(code) => {
                let Some(key) = HoldKey::from_code(code).filter(|k| self.down.contains(k)) else {
                    return Vec::new();
                };
                self.down.retain(|k| *k != key);
                if self.combo.contains(&key) {
                    self.machine.event(KeyEvent::Release, now)
                } else {
                    Vec::new()
                }
            }
            Edge::Button => self.other(now, !self.down.is_empty()),
        }
    }

    /// The X server is gone. A running hold is spoiled, not finished: its real
    /// end was not seen, and nobody may type what was said so far.
    fn server_gone(&mut self, now: Instant) -> Vec<Do> {
        let mut out = self.machine.event(KeyEvent::Stray, now);
        out.extend(self.set_roles(Roles::default()));
        out
    }

    fn other(&mut self, now: Instant, held: bool) -> Vec<Do> {
        if !held {
            return Vec::new();
        }
        self.open = false;
        self.machine.event(KeyEvent::Stray, now)
    }

    fn tick(&mut self, now: Instant) -> Vec<Do> {
        let out = self.machine.tick(now);
        self.seen(out)
    }

    /// Any event means that the hold has started or is spoiled.
    fn seen(&mut self, out: Vec<Do>) -> Vec<Do> {
        self.open &= !out.iter().any(|d| matches!(d, Do::Emit(_)));
        out
    }

    /// Keys whose release was never reported (screen lock, VT switch).
    fn lost(&self, map: &[u8; 32]) -> Vec<u8> {
        let codes = self.down.iter().map(|k| k.code());
        codes.filter(|c| !is_down(map, *c)).collect()
    }

    /// The server's key state, asked for after `edges` edges. A key that was
    /// pressed since then is not in it, so an outdated answer says nothing.
    fn keymap(&mut self, map: &[u8; 32], edges: u64, now: Instant) -> Vec<Do> {
        if edges != self.edges {
            return Vec::new();
        }
        let lost = self.lost(map).into_iter();
        lost.flat_map(|c| self.edge(Edge::Up(c), now)).collect()
    }
}

/// `set-keys`: the roles, and why some were refused.
fn roles_from(talk: &str, card: &str, dictate: &str) -> (Roles, BTreeMap<Role, String>) {
    let mut roles = Roles::default();
    let mut refused = BTreeMap::new();
    let named = [
        (Role::Dictate, dictate),
        (Role::Talk, talk),
        (Role::Card, card),
    ];
    for (role, name) in named {
        match parse_combo(name) {
            Ok(None) => {}
            Ok(Some(c)) => match roles.role_of(&c) {
                Some(other) => {
                    refused.insert(role, format!("the same key as {}", other.as_str()));
                }
                None => {
                    roles.0.insert(role, c);
                }
            },
            Err(e) => {
                refused.insert(role, e);
            }
        }
    }
    (roles, refused)
}

// ---------------------------------------------------------------- process

enum Msg {
    Line(String),
    Eof,
    Edge(Edge, Instant),
    /// The server's key state, asked for when `edges` edges had been read.
    Keymap([u8; 32], u64),
    Lost(String),
}

fn say(v: &Value) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{v}")?;
    out.flush()
}

fn emit(todo: Vec<Do>) -> std::io::Result<()> {
    for d in todo {
        // Every other key is watched all the time: nothing to do for
        // `Watch` and `Unwatch`.
        if let Do::Emit(e) = d {
            say(&e.to_value())?;
        }
    }
    Ok(())
}

fn read_stdin(tx: &Sender<Msg>) {
    let mut input = BufReader::new(std::io::stdin());
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(1..)) {
            let _ = tx.send(Msg::Eof);
            return;
        }
        let text = String::from_utf8_lossy(&line).trim().to_owned();
        if !text.is_empty() && tx.send(Msg::Line(text)).is_err() {
            return;
        }
    }
}

/// The one request of this watcher that the shared protocol does not have.
fn taken_request(line: &str) -> Option<bool> {
    let v: Value = serde_json::from_str(line).ok()?;
    (v["op"] == "taken").then(|| v["on"] == true)
}

/// Handle one request line. `false`: `quit`.
fn request(line: &str, t: &mut Tracker) -> std::io::Result<bool> {
    if let Some(on) = taken_request(line) {
        emit(t.set_taken(on, Instant::now()))?;
        return Ok(true);
    }
    let (id, req) = match proto::parse_request(line) {
        Ok(r) => r,
        Err((id, e)) => return say(&proto::response(&id, &Err(e))).map(|()| true),
    };
    let result = match req {
        Request::SetKeys {
            talk,
            card,
            dictate,
        } => {
            let (roles, refused) = roles_from(&talk, &card, &dictate);
            let bound: Vec<&str> = roles.0.keys().map(|r| r.as_str()).collect();
            let refused: serde_json::Map<String, Value> = refused
                .into_iter()
                .map(|(r, why)| (r.as_str().to_owned(), json!(why)))
                .collect();
            emit(t.set_roles(roles))?;
            Ok(json!({"bound": bound, "refused": refused}))
        }
        Request::Quit => {
            say(&proto::response(&id, &Ok(proto::empty())))?;
            return Ok(false);
        }
        _ => Err("hold-watch knows set-keys and quit only".to_owned()),
    };
    say(&proto::response(&id, &result)).map(|()| true)
}

fn serve() -> std::io::Result<ExitCode> {
    let watch = match x::Watch::connect() {
        Ok(w) => std::sync::Arc::new(w),
        Err(e) => {
            say(&Event::Unavailable {
                reason: format!("{e:#}"),
            }
            .to_value())?;
            return Ok(ExitCode::SUCCESS);
        }
    };
    say(&json!({
        "ev": "ready", "proto": proto::PROTO, "mechanism": "xi2", "xwayland": watch.xwayland()
    }))?;
    let (tx, rx) = mpsc::channel();
    let (events, sink) = (watch.clone(), tx.clone());
    std::thread::Builder::new()
        .name("xi2-events".into())
        .spawn(move || {
            loop {
                let msg = match events.next() {
                    Ok(e) => Msg::Edge(e, Instant::now()),
                    Err(e) => Msg::Lost(format!("{e:#}")),
                };
                let last = matches!(msg, Msg::Lost(_));
                if sink.send(msg).is_err() || last {
                    return;
                }
            }
        })?;
    // The key state is asked for on a thread of its own: a server that hangs
    // must not hold up the timer that ends a hold.
    let (ask, asked) = mpsc::sync_channel::<u64>(1);
    let sink = tx.clone();
    std::thread::Builder::new()
        .name("key-state".into())
        .spawn(move || {
            for edges in asked {
                if let Ok(map) = watch.keys_down()
                    && sink.send(Msg::Keymap(map, edges)).is_err()
                {
                    return;
                }
            }
        })?;
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || read_stdin(&tx))?;

    let mut t = Tracker::new();
    let mut next_check = Instant::now() + CHECK;
    let mut pending: Option<Msg> = None;
    loop {
        let until = t
            .machine
            .deadline()
            .map_or(next_check, |d| d.min(next_check));
        // Nothing is held: sleep until something happens.
        let wait = if t.down.is_empty() {
            Duration::from_secs(3600)
        } else {
            until.saturating_duration_since(Instant::now())
        };
        let msg = match pending.take() {
            Some(m) => Ok(m),
            None => rx.recv_timeout(wait),
        };
        match msg {
            Ok(Msg::Line(l)) => {
                if !request(&l, &mut t)? {
                    return Ok(ExitCode::SUCCESS);
                }
            }
            Ok(Msg::Edge(e, at)) => {
                if t.down.is_empty() {
                    next_check = at + CHECK;
                }
                if t.is_other(e) {
                    say(&json!({"ev": "other"}))?;
                }
                emit(t.edge(e, at))?;
            }
            Ok(Msg::Keymap(map, edges)) => emit(t.keymap(&map, edges, Instant::now()))?,
            Ok(Msg::Eof) | Err(RecvTimeoutError::Disconnected) => return Ok(ExitCode::SUCCESS),
            Ok(Msg::Lost(why)) => {
                emit(t.server_gone(Instant::now()))?;
                say(&Event::Error {
                    msg: format!("the X server is gone: {why}"),
                }
                .to_value())?;
                return Ok(ExitCode::FAILURE);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        // Everything that is waiting is read before the timer: a release that
        // is already there must not come after its hold.
        pending = rx.try_recv().ok();
        if pending.is_some() {
            continue;
        }
        let now = Instant::now();
        emit(t.tick(now))?;
        if now >= next_check {
            next_check = now + CHECK;
            if !t.down.is_empty() {
                // Full: the last question is not answered yet.
                let _ = ask.try_send(t.edges);
            }
        }
    }
}

pub fn run() -> ExitCode {
    serve().unwrap_or_else(|e| {
        // A closed stdout is the caller's end, like a closed stdin.
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RCTRL: u8 = 105;
    const RSHIFT: u8 = 62;
    const RALT: u8 = 108;
    const C: u8 = 54;

    fn tracker() -> Tracker {
        let mut t = Tracker::new();
        let (roles, refused) =
            roles_from("right-control+right-shift", "right-option", "right-control");
        assert!(refused.is_empty());
        t.set_roles(roles);
        t
    }

    /// Feed `(ms, edge)` and collect `(ms, event)`, with a tick every 10 ms.
    fn play(t: &mut Tracker, script: &[(u64, Edge)]) -> Vec<(u64, String)> {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut out = Vec::new();
        let mut keep = |ms, todo: Vec<Do>| {
            for d in todo {
                if let Do::Emit(e) = d {
                    let v = e.to_value();
                    let s = match v["ev"].as_str().unwrap() {
                        "hold" => format!("{} {}", v["key"].as_str().unwrap(), v["down"]),
                        other => other.to_owned(),
                    };
                    out.push((ms, s));
                }
            }
        };
        let end = script.last().unwrap().0 + 1000;
        for ms in (0..=end).step_by(10) {
            for (_, e) in script.iter().filter(|(m, _)| *m == ms) {
                keep(ms, t.edge(*e, at(ms)));
            }
            keep(ms, t.tick(at(ms)));
        }
        out
    }

    fn list(l: &[(u64, &str)]) -> Vec<(u64, String)> {
        l.iter().map(|(m, s)| (*m, (*s).to_owned())).collect()
    }

    #[test]
    fn each_role_and_taps() {
        use Edge::{Down, Up};
        let mut t = tracker();
        assert_eq!(
            play(&mut t, &[(0, Down(RCTRL)), (1000, Up(RCTRL))]),
            list(&[(400, "dictate true"), (1000, "dictate false")])
        );
        assert_eq!(
            play(&mut t, &[(0, Down(RALT)), (1000, Up(RALT))]),
            list(&[(250, "card true"), (1000, "card false")])
        );
        assert!(play(&mut t, &[(0, Down(RCTRL)), (300, Up(RCTRL))]).is_empty());
        for (a, b) in [(RCTRL, RSHIFT), (RSHIFT, RCTRL)] {
            assert_eq!(
                play(
                    &mut t,
                    &[(0, Down(a)), (100, Down(b)), (900, Up(a)), (950, Up(b))]
                ),
                list(&[(350, "talk true"), (900, "talk false")])
            );
        }
    }

    #[test]
    fn a_stray_is_reported_and_the_release_comes_when_it_comes() {
        use Edge::{Button, Down, Up};
        let mut t = tracker();
        assert_eq!(
            play(
                &mut t,
                &[
                    (0, Down(RCTRL)),
                    (600, Down(C)),
                    (650, Up(C)),
                    (700, Button),
                    // A second hold key is a stray too; its release is not ours.
                    (800, Down(RSHIFT)),
                    (900, Up(RSHIFT)),
                    (1500, Up(RCTRL))
                ]
            ),
            list(&[
                (400, "dictate true"),
                (600, "stray"),
                (1500, "dictate false")
            ])
        );
        // Before the delay: nothing at all. A key that was down before the
        // hold is no stray.
        let quick = [(0, Down(RCTRL)), (100, Down(C)), (1500, Up(RCTRL))];
        assert!(play(&mut t, &quick).is_empty());
        assert_eq!(
            play(
                &mut t,
                &[
                    (0, Down(C)),
                    (100, Down(RCTRL)),
                    (600, Up(C)),
                    (700, Up(RCTRL))
                ]
            ),
            list(&[(500, "dictate true"), (700, "dictate false")])
        );
    }

    #[test]
    fn repeats_and_unassigned_keys() {
        use Edge::{Down, Up};
        let mut t = tracker();
        assert_eq!(
            play(
                &mut t,
                &[
                    (0, Down(RCTRL)),
                    (500, Down(RCTRL)),
                    (530, Down(RCTRL)),
                    (1000, Up(RCTRL))
                ]
            ),
            list(&[(400, "dictate true"), (1000, "dictate false")])
        );
        // Right Shift without a role is like any other key.
        let (roles, _) = roles_from("off", "off", "right-control");
        t.set_roles(roles);
        assert!(play(&mut t, &[(0, Down(RSHIFT)), (900, Up(RSHIFT))]).is_empty());
        // Assigning the same keys during a hold changes nothing.
        let now = Instant::now();
        t.edge(Down(RCTRL), now);
        assert_eq!(t.tick(now + Duration::from_secs(1)).len(), 1);
        let (same, _) = roles_from("off", "off", "right-control");
        assert!(t.set_roles(same).is_empty());
        assert!(!t.edge(Up(RCTRL), now + Duration::from_secs(2)).is_empty());
        assert_eq!(
            play(
                &mut t,
                &[(0, Down(RCTRL)), (600, Down(RSHIFT)), (900, Up(RCTRL))]
            ),
            list(&[
                (400, "dictate true"),
                (600, "stray"),
                (900, "dictate false")
            ])
        );
    }

    /// The loop reads every waiting edge (each with the time it was read)
    /// before it looks at the clock.
    #[test]
    fn a_tap_read_late_is_still_a_tap() {
        let mut t = tracker();
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        assert!(t.edge(Edge::Down(RCTRL), t0).len() == 1, "watch only");
        let up = t.edge(Edge::Up(RCTRL), t0 + ms(120));
        assert!(!up.iter().any(|d| matches!(d, Do::Emit(_))));
        assert!(t.tick(t0 + ms(5000)).is_empty());
    }

    #[test]
    fn a_lost_release_is_found_in_the_key_state() {
        let mut t = tracker();
        t.edge(Edge::Down(RCTRL), Instant::now());
        let mut map = [0u8; 32];
        assert_eq!(t.lost(&map), [RCTRL]);
        map[usize::from(RCTRL / 8)] |= 1 << (RCTRL % 8);
        assert!(t.lost(&map).is_empty());
        // An answer from before the last edge is ignored, a fresh one ends the
        // press.
        let (now, asked) = (Instant::now(), t.edges);
        t.edge(Edge::Down(RSHIFT), now);
        t.keymap(&map, asked, now);
        assert_eq!(t.down.len(), 2);
        t.keymap(&[0; 32], t.edges, now);
        assert!(t.down.is_empty());
    }

    #[test]
    fn a_hold_is_spoiled_when_the_server_goes() {
        let ends = |held_ms: u64| {
            let mut t = tracker();
            let t0 = Instant::now();
            t.edge(Edge::Down(RCTRL), t0);
            let now = t0 + Duration::from_millis(held_ms);
            t.tick(now);
            let mut out = t.server_gone(now);
            out.retain(|d| matches!(d, Do::Emit(_)));
            out
        };
        let up = Event::Hold {
            key: Role::Dictate,
            down: false,
        };
        assert_eq!(ends(1000), [Do::Emit(Event::Stray), Do::Emit(up)]);
        assert!(ends(100).is_empty(), "not started yet");
    }

    /// Without any answer from the server the timer alone ends a hold.
    #[test]
    fn a_hold_ends_when_the_server_never_answers() {
        let mut t = tracker();
        let t0 = Instant::now();
        t.edge(Edge::Down(RCTRL), t0);
        assert_eq!(t.tick(t0 + Duration::from_secs(1)).len(), 1);
        let end = t.machine.deadline().expect("a hold has an end");
        assert!(end < t0 + Duration::from_secs(130));
        let out = t.tick(end);
        assert!(
            out.iter()
                .any(|d| matches!(d, Do::Emit(Event::Hold { down: false, .. })))
        );
    }

    #[test]
    fn refusals() {
        let (roles, refused) = roles_from("right-control", "f99", "right-control");
        assert_eq!(roles.0.len(), 1);
        assert_eq!(refused[&Role::Talk], "the same key as dictate");
        assert!(refused[&Role::Card].contains("f99"));
    }

    #[test]
    fn left_keys_hold_and_are_not_their_right_twins() {
        use Edge::{Down, Up};
        const LCTRL: u8 = 37;
        const LALT: u8 = 64;
        let mut t = Tracker::new();
        let (roles, refused) = roles_from("left-control+left-option", "off", "left-control");
        assert!(refused.is_empty(), "{refused:?}");
        t.set_roles(roles);
        assert_eq!(
            play(&mut t, &[(0, Down(LCTRL)), (1000, Up(LCTRL))]),
            list(&[(400, "dictate true"), (1000, "dictate false")])
        );
        assert!(play(&mut t, &[(0, Down(RCTRL)), (1000, Up(RCTRL))]).is_empty());
        assert_eq!(
            play(
                &mut t,
                &[
                    (0, Down(LCTRL)),
                    (100, Down(LALT)),
                    (900, Up(LCTRL)),
                    (950, Up(LALT))
                ]
            ),
            list(&[(350, "talk true"), (900, "talk false")])
        );
        // Ctrl+C, slowly.
        let copy = [
            (0, Down(LCTRL)),
            (200, Down(C)),
            (250, Up(C)),
            (900, Up(LCTRL)),
        ];
        assert!(play(&mut t, &copy).is_empty());
    }

    /// While the caller's own key is down nothing starts here, and every other
    /// key is told, but not which one.
    #[test]
    fn a_taken_key_keeps_the_others_from_holding() {
        use Edge::{Button, Down, Up};
        let mut t = tracker();
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(2);
        let said = |out: Vec<Do>| out.iter().any(|d| matches!(d, Do::Emit(_)));
        // Pressed before it: the pending hold is over.
        t.edge(Down(RCTRL), t0);
        assert!(!said(t.set_taken(true, t0)));
        assert!(!said(t.tick(later)));
        assert!(!t.is_other(Down(RCTRL)), "it was down already");
        assert!(t.is_other(Down(RSHIFT)) && t.is_other(Down(C)) && t.is_other(Button));
        assert!(!t.is_other(Up(C)));
        assert!(!said(t.edge(Down(RSHIFT), later)));
        assert!(!said(t.set_taken(false, later)));
        assert!(!t.is_other(Down(C)));
        // Still down from then: no hold until all of them were up.
        assert!(!said(t.tick(later + Duration::from_secs(2))));
        t.edge(Up(RCTRL), later);
        t.edge(Up(RSHIFT), later);
        assert_eq!(
            play(&mut t, &[(0, Down(RCTRL)), (1000, Up(RCTRL))]),
            list(&[(400, "dictate true"), (1000, "dictate false")])
        );
        assert_eq!(taken_request(r#"{"op":"taken","on":true}"#), Some(true));
        assert_eq!(taken_request(r#"{"op":"taken"}"#), Some(false));
        assert_eq!(taken_request(r#"{"op":"quit"}"#), None);
    }

    /// The module can only send the X requests it imports by name. Pinned
    /// here: a new import is a reviewed change, and nothing that makes input,
    /// grabs or messages can get in through a glob or an extension trait.
    #[test]
    fn x_side_is_listen_only() {
        let src = include_str!("mod.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let x = &code[code.find("\nmod x {").unwrap()..code.find("// ---").unwrap()];
        let uses: Vec<String> = x
            .split("use ")
            .skip(1)
            .map(|u| {
                let u = u.split(';').next().unwrap();
                u.chars().filter(|c| !c.is_whitespace()).collect()
            })
            .collect();
        assert_eq!(
            uses,
            [
                "anyhow::{Context,Result,anyhow,bail}",
                "x11rb::connection::{Connectionas_,RequestConnectionas_}",
                "x11rb::protocol::Event",
                "x11rb::protocol::xinput::{EventMask,KeyEventFlags,X11_EXTENSION_NAME,\
                 XIEventMask,xi_query_version,xi_select_events,}",
                "x11rb::protocol::xproto::query_keymap",
                "x11rb::rust_connection::RustConnection",
                "super::Edge",
            ]
        );
        // Full paths inside the module, or X calls outside of it.
        assert_eq!(x.matches("x11rb::").count(), 6, "5 imports and connect()");
        assert_eq!(code.matches("x11rb::").count(), 6, "no X outside mod x");
        assert_eq!(x.matches("send_").count(), 0, "no raw request sending");
        // Nothing else of this crate (its input half sends keys) by a path in
        // a function body, here or in the two shared files.
        assert_eq!(code.matches("crate::").count(), 0);
        assert_eq!(x.matches("super::").count(), 1, "only Edge");
        for shared in [include_str!("hold.rs"), include_str!("proto.rs")] {
            let code = shared.split("#[cfg(test)]").next().unwrap();
            for word in ["x11rb", "crate::", "super::super"] {
                assert_eq!(code.matches(word).count(), 0, "{word}");
            }
        }
    }
}
