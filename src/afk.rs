use std::collections::{HashMap, HashSet};
use std::os::fd::AsFd;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::sleep;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{Connection as WaylandConnection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notification_v1::{
    self, ExtIdleNotificationV1,
};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::{
    self, ExtIdleNotifierV1,
};
use zbus::export::ordered_stream::OrderedStreamExt;
use zbus::fdo::{DBusProxy, PropertiesChanged};
use zbus::message::Type as MessageType;
use zbus::{Connection, MatchRule, MessageStream, proxy};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfkEvent {
    Pause,
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InhibitSource {
    Mpris,
    PowerManagement,
    SessionManager,
    Logind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AfkSignal {
    ScreenLocked(bool),
    Sleeping(bool),
    Idle(bool),
    Inhibit { source: InhibitSource, active: bool },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct AfkState {
    screen_locked: bool,
    sleeping: bool,
    user_idle: bool,
    mpris_playing: bool,
    pm_inhibited: bool,
    session_inhibited: bool,
    logind_inhibited: bool,
    is_paused: bool,
}

impl AfkState {
    pub fn is_inhibited(&self) -> bool {
        self.mpris_playing
            || self.pm_inhibited
            || self.session_inhibited
            || self.logind_inhibited
    }

    pub fn should_pause(&self) -> bool {
        self.screen_locked || self.sleeping || (self.user_idle && !self.is_inhibited())
    }

    pub fn handle_signal(&mut self, signal: AfkSignal) -> Option<AfkEvent> {
        match signal {
            AfkSignal::ScreenLocked(active) => self.screen_locked = active,
            AfkSignal::Sleeping(active) => self.sleeping = active,
            AfkSignal::Idle(active) => self.user_idle = active,
            AfkSignal::Inhibit { source, active } => match source {
                InhibitSource::Mpris => self.mpris_playing = active,
                InhibitSource::PowerManagement => self.pm_inhibited = active,
                InhibitSource::SessionManager => self.session_inhibited = active,
                InhibitSource::Logind => self.logind_inhibited = active,
            },
        }

        let next_paused = self.should_pause();
        if next_paused != self.is_paused {
            self.is_paused = next_paused;
            Some(if next_paused {
                AfkEvent::Pause
            } else {
                AfkEvent::Resume
            })
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct SeatIdleTracker {
    seats: HashMap<u32, bool>,
    emitted_idle: bool,
}

impl SeatIdleTracker {
    pub fn add_seat(&mut self, name: u32) -> Option<bool> {
        self.seats.insert(name, false);
        self.sync()
    }

    pub fn remove_seat(&mut self, name: u32) -> Option<bool> {
        self.seats.remove(&name);
        self.sync()
    }

    pub fn set_seat_idle(&mut self, name: u32, is_idle: bool) -> Option<bool> {
        if let Some(slot) = self.seats.get_mut(&name) {
            *slot = is_idle;
        } else {
            self.seats.insert(name, is_idle);
        }
        self.sync()
    }

    pub fn reset(&mut self) -> Option<bool> {
        self.seats.clear();
        if self.emitted_idle {
            self.emitted_idle = false;
            Some(false)
        } else {
            None
        }
    }

    fn sync(&mut self) -> Option<bool> {
        let all_idle = !self.seats.is_empty() && self.seats.values().all(|&idle| idle);
        if all_idle != self.emitted_idle {
            self.emitted_idle = all_idle;
            Some(all_idle)
        } else {
            None
        }
    }
}

fn idle_timeout_to_ms(idle_timeout_secs: u64) -> Option<u32> {
    if idle_timeout_secs == 0 {
        None
    } else {
        Some(idle_timeout_secs.saturating_mul(1000).min(u32::MAX as u64) as u32)
    }
}

fn has_idle_inhibit_token(block_inhibited: &str) -> bool {
    block_inhibited.split(':').any(|part| part.trim() == "idle")
}

struct WaylandIdleState {
    tx: UnboundedSender<AfkSignal>,
    timeout_ms: u32,
    notifier_global: Option<(u32, u32)>,
    notifier: Option<ExtIdleNotifierV1>,
    pending_seats: Vec<(u32, u32)>,
    bound_seats: HashMap<u32, (WlSeat, ExtIdleNotificationV1)>,
    tracker: SeatIdleTracker,
}

impl WaylandIdleState {
    fn new(tx: UnboundedSender<AfkSignal>, timeout_ms: u32) -> Self {
        Self {
            tx,
            timeout_ms,
            notifier_global: None,
            notifier: None,
            pending_seats: Vec::new(),
            bound_seats: HashMap::new(),
            tracker: SeatIdleTracker::default(),
        }
    }

    fn bind_seat(&mut self, registry: &WlRegistry, name: u32, version: u32, qh: &QueueHandle<Self>) {
        let Some(notifier) = &self.notifier else {
            return;
        };
        if self.bound_seats.contains_key(&name) {
            return;
        }
        let seat = registry.bind::<WlSeat, _, _>(name, version.min(1), qh, ());
        let notif = notifier.get_idle_notification(self.timeout_ms, &seat, qh, name);
        self.bound_seats.insert(name, (seat, notif));
        if let Some(idle) = self.tracker.add_seat(name) {
            let _ = self.tx.send(AfkSignal::Idle(idle));
        }
    }
}

impl Dispatch<WlRegistry, ()> for WaylandIdleState {
    fn event(
        state: &mut Self,
        proxy: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &WaylandConnection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == ExtIdleNotifierV1::interface().name {
                    state.notifier_global = Some((name, version));
                } else if interface == WlSeat::interface().name {
                    if state.notifier.is_some() {
                        state.bind_seat(proxy, name, version, qh);
                    } else {
                        state.pending_seats.push((name, version));
                    }
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.pending_seats.retain(|&(n, _)| n != name);
                if let Some((_seat, notif)) = state.bound_seats.remove(&name) {
                    notif.destroy();
                    if let Some(idle) = state.tracker.remove_seat(name) {
                        let _ = state.tx.send(AfkSignal::Idle(idle));
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for WaylandIdleState {
    fn event(
        _state: &mut Self,
        _proxy: &WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &WaylandConnection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotifierV1, ()> for WaylandIdleState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtIdleNotifierV1,
        _event: ext_idle_notifier_v1::Event,
        _data: &(),
        _conn: &WaylandConnection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotificationV1, u32> for WaylandIdleState {
    fn event(
        state: &mut Self,
        _proxy: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        seat_name: &u32,
        _conn: &WaylandConnection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => {
                if let Some(idle) = state.tracker.set_seat_idle(*seat_name, true) {
                    let _ = state.tx.send(AfkSignal::Idle(idle));
                }
            }
            ext_idle_notification_v1::Event::Resumed => {
                if let Some(idle) = state.tracker.set_seat_idle(*seat_name, false) {
                    let _ = state.tx.send(AfkSignal::Idle(idle));
                }
            }
            _ => {}
        }
    }
}

enum WaylandIdleOutcome {
    Stopped,
    Unsupported,
    Disconnected { was_connected: bool },
}

async fn run_wayland_idle_session(
    tx: &UnboundedSender<AfkSignal>,
    timeout_ms: u32,
) -> WaylandIdleOutcome {
    if tx.is_closed() {
        return WaylandIdleOutcome::Stopped;
    }

    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("WAYLAND_SOCKET").is_none()
    {
        return WaylandIdleOutcome::Unsupported;
    }

    let conn = match WaylandConnection::connect_to_env() {
        Ok(c) => c,
        Err(_) => return WaylandIdleOutcome::Disconnected { was_connected: false },
    };

    let display = conn.display();
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut state = WaylandIdleState::new(tx.clone(), timeout_ms);

    let registry = display.get_registry(&qh, ());
    if event_queue.roundtrip(&mut state).is_err() {
        return WaylandIdleOutcome::Disconnected { was_connected: false };
    }

    let Some((name, version)) = state.notifier_global else {
        return WaylandIdleOutcome::Unsupported;
    };

    let notifier = registry.bind::<ExtIdleNotifierV1, _, _>(name, version.min(1), &qh, ());
    state.notifier = Some(notifier);

    let pending_seats = std::mem::take(&mut state.pending_seats);
    for (seat_name, seat_version) in pending_seats {
        state.bind_seat(&registry, seat_name, seat_version, &qh);
    }

    if event_queue.roundtrip(&mut state).is_err() {
        if let Some(idle) = state.tracker.reset() {
            let _ = tx.send(AfkSignal::Idle(idle));
        }
        return WaylandIdleOutcome::Disconnected { was_connected: false };
    }

    let owned_fd = match conn.as_fd().try_clone_to_owned() {
        Ok(fd) => fd,
        Err(_) => {
            if let Some(idle) = state.tracker.reset() {
                let _ = tx.send(AfkSignal::Idle(idle));
            }
            return WaylandIdleOutcome::Disconnected { was_connected: false };
        }
    };
    let async_fd = match unsafe { AsyncFd::register(owned_fd) } {
        Ok(fd) => fd,
        Err(_) => {
            if let Some(idle) = state.tracker.reset() {
                let _ = tx.send(AfkSignal::Idle(idle));
            }
            return WaylandIdleOutcome::Disconnected { was_connected: false };
        }
    };

    let outcome = loop {
        if tx.is_closed() {
            break WaylandIdleOutcome::Stopped;
        }
        if conn.flush().is_err() {
            break WaylandIdleOutcome::Disconnected { was_connected: true };
        }
        if event_queue.dispatch_pending(&mut state).is_err() {
            break WaylandIdleOutcome::Disconnected { was_connected: true };
        }

        let read_guard = match event_queue.prepare_read() {
            Some(guard) => guard,
            None => {
                if event_queue.dispatch_pending(&mut state).is_err() {
                    break WaylandIdleOutcome::Disconnected { was_connected: true };
                }
                continue;
            }
        };

        tokio::select! {
            _ = tx.closed() => {
                drop(read_guard);
                break WaylandIdleOutcome::Stopped;
            }
            res = async_fd.readable() => {
                let mut guard = match res {
                    Ok(g) => g,
                    Err(_) => break WaylandIdleOutcome::Disconnected { was_connected: true },
                };
                guard.clear_ready();
                if let Err(e) = read_guard.read() {
                    if matches!(e, wayland_client::backend::WaylandError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::WouldBlock) {
                        continue;
                    }
                    break WaylandIdleOutcome::Disconnected { was_connected: true };
                }
                if event_queue.dispatch_pending(&mut state).is_err() {
                    break WaylandIdleOutcome::Disconnected { was_connected: true };
                }
            }
        }
    };

    if matches!(outcome, WaylandIdleOutcome::Disconnected { .. })
        && let Some(idle) = state.tracker.reset()
    {
        let _ = tx.send(AfkSignal::Idle(idle));
    }

    outcome
}

fn spawn_wayland_idle_watcher(tx: UnboundedSender<AfkSignal>, idle_timeout_secs: u64) {
    let Some(timeout_ms) = idle_timeout_to_ms(idle_timeout_secs) else {
        return;
    };

    tokio::spawn(async move {
        loop {
            if tx.is_closed() {
                break;
            }

            match run_wayland_idle_session(&tx, timeout_ms).await {
                WaylandIdleOutcome::Stopped | WaylandIdleOutcome::Unsupported => break,
                WaylandIdleOutcome::Disconnected { was_connected } => {
                    if was_connected {
                        eprintln!(
                            "[waytime] Wayland idle connection lost, attempting reconnect in 2s..."
                        );
                    }
                    tokio::select! {
                        _ = tx.closed() => break,
                        _ = sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }
    });
}

#[proxy(
    default_service = "org.freedesktop.ScreenSaver",
    default_path = "/org/freedesktop/ScreenSaver",
    interface = "org.freedesktop.ScreenSaver"
)]
trait ScreenSaver {
    #[zbus(signal)]
    fn active_changed(&self, active: bool) -> zbus::Result<()>;

    fn get_active(&self) -> zbus::Result<bool>;
}

#[proxy(
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1",
    interface = "org.freedesktop.login1.Manager"
)]
trait Login1Manager {
    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

async fn query_mpris_playing(conn: &Connection, dest: &str) -> bool {
    let Ok(reply) = conn
        .call_method(
            Some(dest),
            "/org/mpris/MediaPlayer2",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.mpris.MediaPlayer2.Player", "PlaybackStatus"),
        )
        .await
    else {
        return false;
    };

    reply
        .body()
        .deserialize::<zbus::zvariant::OwnedValue>()
        .ok()
        .and_then(|v| String::try_from(v).ok())
        .is_some_and(|status| status == "Playing")
}

async fn spawn_mpris_watcher(conn: Connection, tx: UnboundedSender<AfkSignal>) {
    let Ok(dbus_proxy) = DBusProxy::new(&conn).await else {
        return;
    };
    let Ok(mut owner_stream) = dbus_proxy.receive_name_owner_changed().await else {
        return;
    };
    let Ok(prop_rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .and_then(|b| b.member("PropertiesChanged"))
        .and_then(|b| b.path("/org/mpris/MediaPlayer2"))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(mut prop_stream) = MessageStream::for_match_rule(prop_rule, &conn, None).await else {
        return;
    };

    tokio::spawn(async move {
        let mut mpris_owners: HashMap<String, String> = HashMap::new();
        let mut playing_owners: HashSet<String> = HashSet::new();

        if let Ok(names) = dbus_proxy.list_names().await {
            for name in names {
                let name_str = name.as_str().to_string();
                if !name_str.starts_with("org.mpris.MediaPlayer2.") {
                    continue;
                }
                if let Ok(owner) = dbus_proxy.get_name_owner(name.into_inner()).await {
                    let owner_str = owner.as_str().to_string();
                    let is_playing = query_mpris_playing(&conn, &owner_str).await;
                    mpris_owners.insert(name_str, owner_str.clone());
                    if is_playing {
                        playing_owners.insert(owner_str);
                    }
                }
            }
        }

        if tx
            .send(AfkSignal::Inhibit {
                source: InhibitSource::Mpris,
                active: !playing_owners.is_empty(),
            })
            .is_err()
        {
            return;
        }

        loop {
            tokio::select! {
                _ = tx.closed() => break,
                maybe_owner = owner_stream.next() => {
                    let Some(signal) = maybe_owner else { break; };
                    let Ok(args) = signal.args() else { continue; };
                    let name = args.name().as_str();
                    if !name.starts_with("org.mpris.MediaPlayer2.") {
                        continue;
                    }

                    if let Some(old_owner) = args.old_owner().as_ref().map(|u| u.as_str()) {
                        mpris_owners.remove(name);
                        if !mpris_owners.values().any(|v| v == old_owner) {
                            playing_owners.remove(old_owner);
                        }
                    }

                    if let Some(new_owner) = args.new_owner().as_ref().map(|u| u.as_str()) {
                        let owner_str = new_owner.to_string();
                        let is_playing = query_mpris_playing(&conn, &owner_str).await;
                        mpris_owners.insert(name.to_string(), owner_str.clone());
                        if is_playing {
                            playing_owners.insert(owner_str);
                        } else {
                            playing_owners.remove(&owner_str);
                        }
                    }

                    if tx
                        .send(AfkSignal::Inhibit {
                            source: InhibitSource::Mpris,
                            active: !playing_owners.is_empty(),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                maybe_msg = prop_stream.next() => {
                    let Some(Ok(msg)) = maybe_msg else { continue; };
                    let Some(sender) = msg.header().sender().map(|s| s.as_str().to_string()) else {
                        continue;
                    };
                    let Some(signal) = PropertiesChanged::from_message(msg) else {
                        continue;
                    };
                    let Ok(args) = signal.args() else {
                        continue;
                    };
                    if args.interface_name().as_str() != "org.mpris.MediaPlayer2.Player" {
                        continue;
                    }

                    let mut updated = false;
                    if let Some(val) = args.changed_properties().get("PlaybackStatus")
                        && let Ok(status) = <&str>::try_from(val)
                    {
                        if status == "Playing" {
                            playing_owners.insert(sender);
                        } else {
                            playing_owners.remove(&sender);
                        }
                        updated = true;
                    } else if args.invalidated_properties().contains(&"PlaybackStatus") {
                        if query_mpris_playing(&conn, &sender).await {
                            playing_owners.insert(sender);
                        } else {
                            playing_owners.remove(&sender);
                        }
                        updated = true;
                    }

                    if updated
                        && tx
                            .send(AfkSignal::Inhibit {
                                source: InhibitSource::Mpris,
                                active: !playing_owners.is_empty(),
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
}

async fn query_pm_has_inhibit(conn: &Connection) -> bool {
    for dest in [
        "org.freedesktop.PowerManagement",
        "org.freedesktop.PowerManagement.Inhibit",
    ] {
        if let Ok(reply) = conn
            .call_method(
                Some(dest),
                "/org/freedesktop/PowerManagement/Inhibit",
                Some("org.freedesktop.PowerManagement.Inhibit"),
                "HasInhibit",
                &(),
            )
            .await
            && let Ok(active) = reply.body().deserialize::<bool>()
        {
            return active;
        }
    }
    false
}

async fn spawn_pm_inhibit_watcher(conn: Connection, tx: UnboundedSender<AfkSignal>) {
    let Ok(dbus_proxy) = DBusProxy::new(&conn).await else {
        return;
    };
    let Ok(mut owner_stream) = dbus_proxy.receive_name_owner_changed().await else {
        return;
    };
    let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.PowerManagement.Inhibit")
        .and_then(|b| b.member("HasInhibitChanged"))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await else {
        return;
    };

    tokio::spawn(async move {
        let initial = query_pm_has_inhibit(&conn).await;
        if tx
            .send(AfkSignal::Inhibit {
                source: InhibitSource::PowerManagement,
                active: initial,
            })
            .is_err()
        {
            return;
        }

        loop {
            tokio::select! {
                _ = tx.closed() => break,
                maybe_msg = stream.next() => {
                    let Some(Ok(msg)) = maybe_msg else { continue; };
                    if let Ok(active) = msg.body().deserialize::<bool>()
                        && tx
                            .send(AfkSignal::Inhibit {
                                source: InhibitSource::PowerManagement,
                                active,
                            })
                            .is_err()
                    {
                        break;
                    }
                }
                maybe_owner = owner_stream.next() => {
                    let Some(signal) = maybe_owner else { break; };
                    let Ok(args) = signal.args() else { continue; };
                    let name = args.name().as_str();
                    if name == "org.freedesktop.PowerManagement"
                        || name == "org.freedesktop.PowerManagement.Inhibit"
                    {
                        let active = if args.new_owner().is_some() {
                            query_pm_has_inhibit(&conn).await
                        } else {
                            false
                        };
                        if tx
                            .send(AfkSignal::Inhibit {
                                source: InhibitSource::PowerManagement,
                                active,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    });
}

async fn query_gnome_idle_inhibit(conn: &Connection) -> bool {
    const IDLE_INHIBIT_FLAG: u32 = 8;
    let Ok(reply) = conn
        .call_method(
            Some("org.gnome.SessionManager"),
            "/org/gnome/SessionManager",
            Some("org.gnome.SessionManager"),
            "IsInhibited",
            &IDLE_INHIBIT_FLAG,
        )
        .await
    else {
        return false;
    };
    reply.body().deserialize::<bool>().unwrap_or(false)
}

async fn spawn_gnome_inhibit_watcher(conn: Connection, tx: UnboundedSender<AfkSignal>) {
    let Ok(dbus_proxy) = DBusProxy::new(&conn).await else {
        return;
    };
    let Ok(mut owner_stream) = dbus_proxy.receive_name_owner_changed().await else {
        return;
    };
    let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.gnome.SessionManager")
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await else {
        return;
    };

    tokio::spawn(async move {
        let initial = query_gnome_idle_inhibit(&conn).await;
        if tx
            .send(AfkSignal::Inhibit {
                source: InhibitSource::SessionManager,
                active: initial,
            })
            .is_err()
        {
            return;
        }

        loop {
            tokio::select! {
                _ = tx.closed() => break,
                maybe_msg = stream.next() => {
                    let Some(Ok(msg)) = maybe_msg else { continue; };
                    let header = msg.header();
                    let member = header.member().map(|m| m.as_str());
                    if matches!(member, Some("InhibitorAdded" | "InhibitorRemoved")) {
                        let active = query_gnome_idle_inhibit(&conn).await;
                        if tx
                            .send(AfkSignal::Inhibit {
                                source: InhibitSource::SessionManager,
                                active,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                maybe_owner = owner_stream.next() => {
                    let Some(signal) = maybe_owner else { break; };
                    let Ok(args) = signal.args() else { continue; };
                    if args.name().as_str() == "org.gnome.SessionManager" {
                        let active = if args.new_owner().is_some() {
                            query_gnome_idle_inhibit(&conn).await
                        } else {
                            false
                        };
                        if tx
                            .send(AfkSignal::Inhibit {
                                source: InhibitSource::SessionManager,
                                active,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    });
}

async fn query_logind_idle_inhibit(conn: &Connection) -> bool {
    let Ok(reply) = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Manager", "BlockInhibited"),
        )
        .await
    else {
        return false;
    };

    reply
        .body()
        .deserialize::<zbus::zvariant::OwnedValue>()
        .ok()
        .and_then(|v| String::try_from(v).ok())
        .is_some_and(|s| has_idle_inhibit_token(&s))
}

async fn spawn_logind_inhibit_watcher(conn: Connection, tx: UnboundedSender<AfkSignal>) {
    let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .and_then(|b| b.member("PropertiesChanged"))
        .and_then(|b| b.path("/org/freedesktop/login1"))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await else {
        return;
    };

    tokio::spawn(async move {
        let initial = query_logind_idle_inhibit(&conn).await;
        if tx
            .send(AfkSignal::Inhibit {
                source: InhibitSource::Logind,
                active: initial,
            })
            .is_err()
        {
            return;
        }

        loop {
            tokio::select! {
                _ = tx.closed() => break,
                maybe_msg = stream.next() => {
                    let Some(Ok(msg)) = maybe_msg else { continue; };
                    let Some(signal) = PropertiesChanged::from_message(msg) else {
                        continue;
                    };
                    let Ok(args) = signal.args() else {
                        continue;
                    };
                    if args.interface_name().as_str() != "org.freedesktop.login1.Manager" {
                        continue;
                    }

                    let active_opt = if let Some(val) = args.changed_properties().get("BlockInhibited") {
                        <&str>::try_from(val).ok().map(has_idle_inhibit_token)
                    } else if args.invalidated_properties().contains(&"BlockInhibited") {
                        Some(query_logind_idle_inhibit(&conn).await)
                    } else {
                        None
                    };

                    if let Some(active) = active_opt
                        && tx
                            .send(AfkSignal::Inhibit {
                                source: InhibitSource::Logind,
                                active,
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
}

pub struct AfkWatcher {
    rx: UnboundedReceiver<AfkEvent>,
}

impl AfkWatcher {
    pub async fn new(idle_timeout_secs: u64) -> Result<Self, Box<dyn std::error::Error>> {
        let (raw_tx, mut raw_rx) = unbounded_channel::<AfkSignal>();
        let (tx, rx) = unbounded_channel::<AfkEvent>();

        tokio::spawn(async move {
            let mut state = AfkState::default();
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    maybe_sig = raw_rx.recv() => {
                        let Some(sig) = maybe_sig else { break; };
                        if let Some(event) = state.handle_signal(sig)
                            && tx.send(event).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        spawn_wayland_idle_watcher(raw_tx.clone(), idle_timeout_secs);

        if let Ok(session_conn) = Connection::session().await {
            if let Ok(screensaver) = ScreenSaverProxy::new(&session_conn).await {
                if let Ok(active) = screensaver.get_active().await
                    && active
                {
                    let _ = raw_tx.send(AfkSignal::ScreenLocked(true));
                }
                if let Ok(mut screensaver_stream) = screensaver.receive_active_changed().await {
                    let tx_screensaver = raw_tx.clone();
                    tokio::spawn(async move {
                        while let Some(signal) = screensaver_stream.next().await {
                            if let Ok(args) = signal.args()
                                && tx_screensaver
                                    .send(AfkSignal::ScreenLocked(*args.active()))
                                    .is_err()
                            {
                                break;
                            }
                        }
                    });
                }
            }

            #[allow(clippy::collapsible_if)]
            if let Ok(builder) = ScreenSaverProxy::builder(&session_conn).path("/ScreenSaver") {
                if let Ok(screensaver_alt) = builder.build().await {
                    if let Ok(mut screensaver_alt_stream) =
                        screensaver_alt.receive_active_changed().await
                    {
                        let tx_screensaver_alt = raw_tx.clone();
                        tokio::spawn(async move {
                            while let Some(signal) = screensaver_alt_stream.next().await {
                                if let Ok(args) = signal.args()
                                    && tx_screensaver_alt
                                        .send(AfkSignal::ScreenLocked(*args.active()))
                                        .is_err()
                                {
                                    break;
                                }
                            }
                        });
                    }
                }
            }

            spawn_mpris_watcher(session_conn.clone(), raw_tx.clone()).await;
            spawn_pm_inhibit_watcher(session_conn.clone(), raw_tx.clone()).await;
            spawn_gnome_inhibit_watcher(session_conn, raw_tx.clone()).await;
        }

        if let Ok(system_conn) = Connection::system().await {
            if let Ok(login1) = Login1ManagerProxy::new(&system_conn).await
                && let Ok(mut sleep_stream) = login1.receive_prepare_for_sleep().await
            {
                let tx_sleep = raw_tx.clone();
                tokio::spawn(async move {
                    while let Some(signal) = sleep_stream.next().await {
                        if let Ok(args) = signal.args()
                            && tx_sleep.send(AfkSignal::Sleeping(*args.start())).is_err()
                        {
                            break;
                        }
                    }
                });
            }

            spawn_logind_inhibit_watcher(system_conn, raw_tx).await;
        }

        Ok(Self { rx })
    }

    pub async fn next_event(&mut self) -> Option<AfkEvent> {
        self.rx.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_afk_state_idle_pause_and_resume() {
        let mut state = AfkState::default();

        // Spurious Idle(false) at startup does not emit Resume
        assert_eq!(state.handle_signal(AfkSignal::Idle(false)), None);
        assert_eq!(state.handle_signal(AfkSignal::ScreenLocked(false)), None);

        // Going idle pauses once
        assert_eq!(
            state.handle_signal(AfkSignal::Idle(true)),
            Some(AfkEvent::Pause)
        );
        assert_eq!(state.handle_signal(AfkSignal::Idle(true)), None);

        // Activity resumes once
        assert_eq!(
            state.handle_signal(AfkSignal::Idle(false)),
            Some(AfkEvent::Resume)
        );
        assert_eq!(state.handle_signal(AfkSignal::Idle(false)), None);
    }

    #[test]
    fn test_afk_state_mpris_playing_inhibits_idle() {
        let mut state = AfkState::default();

        // Media starts playing -> no pause/resume change
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Mpris,
                active: true,
            }),
            None
        );

        // User goes idle while media is playing -> stays active (not paused)
        assert_eq!(state.handle_signal(AfkSignal::Idle(true)), None);
        assert!(!state.should_pause());

        // Media pauses/stops while user is still idle -> pauses tracking
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Mpris,
                active: false,
            }),
            Some(AfkEvent::Pause)
        );

        // User moves mouse/keyboard -> resumes tracking
        assert_eq!(
            state.handle_signal(AfkSignal::Idle(false)),
            Some(AfkEvent::Resume)
        );
    }

    #[test]
    fn test_afk_state_dbus_inhibit_and_dual_inhibit() {
        let mut state = AfkState::default();

        // PowerManagement inhibit prevents idle pause
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::PowerManagement,
                active: true,
            }),
            None
        );
        assert_eq!(state.handle_signal(AfkSignal::Idle(true)), None);

        // SessionManager & Logind inhibit also keep tracking active when PM clears
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Mpris,
                active: true,
            }),
            None
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::PowerManagement,
                active: false,
            }),
            None
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::SessionManager,
                active: true,
            }),
            None
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Mpris,
                active: false,
            }),
            None
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Logind,
                active: true,
            }),
            None
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::SessionManager,
                active: false,
            }),
            None
        );

        // Only when the last inhibitor clears while still idle does tracking pause
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Logind,
                active: false,
            }),
            Some(AfkEvent::Pause)
        );
    }

    #[test]
    fn test_afk_state_lock_and_sleep_override_inhibit() {
        let mut state = AfkState::default();

        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Mpris,
                active: true,
            }),
            None
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::PowerManagement,
                active: true,
            }),
            None
        );

        // Screen lock overrides active media/inhibit
        assert_eq!(
            state.handle_signal(AfkSignal::ScreenLocked(true)),
            Some(AfkEvent::Pause)
        );

        // Typing password on lockscreen (Idle(false)) must not resume while locked
        assert_eq!(state.handle_signal(AfkSignal::Idle(true)), None);
        assert_eq!(state.handle_signal(AfkSignal::Idle(false)), None);

        // Unlocking resumes tracking
        assert_eq!(
            state.handle_signal(AfkSignal::ScreenLocked(false)),
            Some(AfkEvent::Resume)
        );

        // System suspend overrides active media/inhibit
        assert_eq!(
            state.handle_signal(AfkSignal::Sleeping(true)),
            Some(AfkEvent::Pause)
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Sleeping(false)),
            Some(AfkEvent::Resume)
        );
    }

    #[test]
    fn test_afk_state_inhibit_resumes_idle_only_pause() {
        let mut state = AfkState::default();

        // Pause solely because of idle
        assert_eq!(
            state.handle_signal(AfkSignal::Idle(true)),
            Some(AfkEvent::Pause)
        );

        // Media playback starts -> resumes tracking
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::Mpris,
                active: true,
            }),
            Some(AfkEvent::Resume)
        );

        // Screen lock pauses even with media playing, and another inhibit does not resume it
        assert_eq!(
            state.handle_signal(AfkSignal::ScreenLocked(true)),
            Some(AfkEvent::Pause)
        );
        assert_eq!(
            state.handle_signal(AfkSignal::Inhibit {
                source: InhibitSource::PowerManagement,
                active: true,
            }),
            None
        );
    }

    #[test]
    fn test_seat_idle_tracker_single_multi_seat_and_disconnect_reset() {
        let mut tracker = SeatIdleTracker::default();

        assert_eq!(tracker.add_seat(1), None);
        assert_eq!(tracker.set_seat_idle(1, true), Some(true));
        assert_eq!(tracker.set_seat_idle(1, true), None);

        // Adding an active second seat resumes
        assert_eq!(tracker.add_seat(2), Some(false));
        // Only seat 1 idle -> still active
        assert_eq!(tracker.set_seat_idle(1, true), None);
        // Seat 2 also idle -> now idle
        assert_eq!(tracker.set_seat_idle(2, true), Some(true));
        // Any seat resuming resumes immediately
        assert_eq!(tracker.set_seat_idle(1, false), Some(false));

        // Removing the active seat while the remaining seat is idle transitions to idle
        assert_eq!(tracker.remove_seat(1), Some(true));

        // Socket disconnect resets idle state cleanly
        assert_eq!(tracker.reset(), Some(false));
        assert_eq!(tracker.reset(), None);
    }

    #[test]
    fn test_idle_timeout_to_ms_and_logind_token_parsing() {
        assert_eq!(idle_timeout_to_ms(0), None);
        assert_eq!(idle_timeout_to_ms(300), Some(300_000));
        assert_eq!(idle_timeout_to_ms(u64::MAX), Some(u32::MAX));

        assert!(!has_idle_inhibit_token(""));
        assert!(!has_idle_inhibit_token("sleep:shutdown"));
        assert!(has_idle_inhibit_token("idle"));
        assert!(has_idle_inhibit_token("sleep:idle:handle-lid-switch"));
    }
}
