//! Schedules probes for every host and keeps the shared state the UI reads.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::alerts::{Alert, AlertSettings, HostAlerts, Watch};
use crate::exit::{self, Exit, ExitChange};
use crate::history::{History, Outcome, Sample};
use crate::icmp::{self, EchoReply};
use crate::network::{self, Networks};
use crate::now_secs;
use crate::paths::Paths;
use crate::target::{self, Family, TargetSpec};
use crate::tcp;
use crate::trace::{Trace, TraceSettings};

/// How long samples are kept (a little over the longest graph window).
const RETENTION_SECS: f64 = 25.0 * 3600.0;
/// Cap per host, so very fast intervals can't use unbounded memory.
const MAX_SAMPLES_PER_HOST: usize = 400_000;
const MAX_EVENTS: usize = 2_000;
const RESOLVE_RETRY: Duration = Duration::from_secs(10);
/// Typical timer overhead on a laptop, used until the first calibration finishes.
const DEFAULT_OVERHEAD_MS: f64 = 0.5;
const CALIBRATION_PROBES: usize = 9;
const CALIBRATION_EVERY: Duration = Duration::from_secs(60);
/// Threads the engine may block in Windows calls: probes, traceroutes and lookups.
const BLOCKING_THREADS: usize = 512;
/// Most host probes out at once. Each holds a blocking thread until it's answered
/// or times out; the other threads are left for traceroutes and lookups.
const MAX_PROBES_OUT: usize = 320;
/// How many of those may be taken by hosts whose last probe wasn't answered, or
/// is still out. Hosts that don't answer are slowed down first, and the rest is
/// kept for hosts that do, so those keep their pace.
const MAX_PROBES_OUT_WAITING: usize = 256;
/// A host whose probe was skipped tries again after this share of the interval,
/// ahead of its next turn, so the same hosts aren't the ones skipped every time.
const SKIPPED_RETRY_DIVISOR: u32 = 4;
/// The least time between two checks of a port, however short the interval. A service
/// sees each check as a visitor that leaves without a word, and some turn an address
/// away when those come too often: OpenSSH, at about one a second.
pub const PORT_INTERVAL_MIN: Duration = Duration::from_secs(2);
/// Ports that never answered take turns this far apart, all of them together, so a
/// subnet's unused addresses get 20 tries a second between them and not 20 each.
const SILENT_PORT_GAP: Duration = Duration::from_millis(50);
/// A streak of lost pings ends when no ping was sent for this many intervals, or
/// [`STREAK_BREAK_MIN_SECS`] if that's longer: the computer slept, or probing was
/// paused, and what was lost before says nothing about now.
const STREAK_BREAK_INTERVALS: f64 = 5.0;
const STREAK_BREAK_MIN_SECS: f64 = 10.0;

/// Settings shared by every host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeSettings {
    /// Time between a host's probes. Ports can take longer: see [`State::interval_of`].
    pub interval: Duration,
    pub timeout: Duration,
    pub payload_len: u16,
    pub ttl: u8,
    /// Consecutive lost probes before a host counts as down.
    pub down_after: u32,
    pub paused: bool,
    /// Check each host's route for the network its traffic leaves through, and ask
    /// Team Cymru who runs the public routers on any route. When this is off, neither
    /// happens: hosts have no [`Exit`], and routes look up no owners.
    pub network_lookups: bool,
}

impl Default for ProbeSettings {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(2),
            payload_len: 32,
            ttl: 128,
            down_after: 3,
            paused: false,
            network_lookups: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostStatus {
    Resolving,
    ResolveFailed,
    /// Resolved; waiting for the first answer.
    Waiting,
    /// Answering. For a port, accepting connections.
    Up,
    Down,
    /// The host is there, but refuses connections to its port.
    Refused,
}

/// One monitored host and everything measured for it.
#[derive(Debug)]
pub struct Host {
    pub id: HostId,
    pub spec: TargetSpec,
    pub addr: Option<IpAddr>,
    pub resolve_error: Option<String>,
    pub status: HostStatus,
    /// When the current status began, in seconds since the UNIX epoch.
    pub status_since: f64,
    pub history: History,
    /// Bumped on every change, so the UI can cache what it derives from the history.
    pub version: u64,
    /// The network this host's traffic leaves through, once found.
    pub exit: Option<Exit>,
    /// Switches to another way out, oldest first.
    pub exit_changes: Vec<ExitChange>,
    /// The ways its traffic took over the last day or so, as the route checks saw them.
    pub paths: Paths,
    /// Alerts of its own, if it has them.
    pub alerts: HostAlerts,
    /// Where it stands with the loss and round-trip limits.
    watch: Watch,
    /// It was up when its latest outage began. Only then is the outage an alert: a host
    /// that never answered, like an unused address in a subnet, didn't stop answering.
    /// Only then is its route checked during the outage, too.
    pub(crate) was_up: bool,
    /// It has replied, or a port has accepted or refused a connection: something is there.
    answered: bool,
    /// When the latest outage began, whether it's no answer or a refused connection now.
    outage_since: f64,
    /// Failed probes in a row, and how many of the latest of those failed alike.
    failures: Streak,
    alike: Streak,
    /// The last of them: when it was sent, and the status it speaks for.
    last_failure: Option<(f64, HostStatus)>,
    /// Next sample to feed into the up/down logic. Probes can finish out of
    /// order (a timeout ends after newer replies), so this walks in send order.
    next_to_process: u64,
}

/// Probes in a row that ended the same way.
#[derive(Clone, Copy, Debug, Default)]
struct Streak {
    count: u32,
    /// When the first of them was sent.
    start: f64,
}

impl Streak {
    fn add(&mut self, t: f64) {
        if self.count == 0 {
            self.start = t;
        }
        self.count += 1;
    }
}

impl Host {
    pub(crate) fn new(id: HostId, spec: TargetSpec, now: f64) -> Self {
        Self {
            id,
            spec,
            addr: None,
            resolve_error: None,
            status: HostStatus::Resolving,
            status_since: now,
            history: History::new(),
            version: 0,
            exit: None,
            exit_changes: Vec::new(),
            paths: Paths::default(),
            alerts: HostAlerts::default(),
            watch: Watch::default(),
            was_up: false,
            answered: false,
            outage_since: now,
            failures: Streak::default(),
            alike: Streak::default(),
            last_failure: None,
            next_to_process: 0,
        }
    }

    pub fn name(&self) -> Cow<'_, str> {
        self.spec.display_name()
    }

    /// The address it's pinged at, once that's known; until then, the host as typed.
    /// With the port, if that's what is checked.
    pub fn address(&self) -> String {
        match (self.addr, self.spec.port) {
            (Some(addr), Some(port)) => SocketAddr::new(addr, port).to_string(),
            (Some(addr), None) => addr.to_string(),
            (None, _) => self.spec.target().into_owned(),
        }
    }

    /// Down, and never heard from: an unused address in a subnet, say, rather than a
    /// host that stopped answering. A host that refused a connection was heard from.
    pub fn never_answered(&self) -> bool {
        self.status == HostStatus::Down && !self.answered
    }

    /// Whether it's a port that waits for a turn among those that never answered.
    fn takes_turns(&self) -> bool {
        self.spec.port.is_some() && self.addr.is_some() && !self.answered
    }

    /// An event of this host, as it's called now.
    pub fn event(&self, at: f64, kind: EventKind) -> Event {
        Event {
            at,
            host: self.id,
            host_name: self.name().into_owned(),
            host_address: self.address(),
            port: self.spec.port,
            kind,
        }
    }

    /// For UI tests: the host answered until `at`, and is down since.
    #[doc(hidden)]
    pub fn go_down_for_test(&mut self, at: f64) {
        self.was_up = true;
        self.answered = true;
        self.status = HostStatus::Down;
        self.status_since = at;
        self.outage_since = at;
    }

    /// For UI tests: the host refuses connections to its port since `at`.
    #[doc(hidden)]
    pub fn refuse_for_test(&mut self, at: f64) {
        self.go_down_for_test(at);
        self.status = HostStatus::Refused;
    }

    /// Stop waiting for probes still out, whose results won't come: the host is off the
    /// list. The up/down logic takes results in the order sent, so it would wait for
    /// them forever once the host is back.
    fn drop_unfinished(&mut self) {
        let from = self.next_to_process.max(self.history.first_seq());
        let dropped = self.history.drop_from(from);
        self.next_to_process = from + dropped;
        self.watch.renumber(dropped);
    }

    /// Update up/down state with one finished sample, returning an event on a change.
    /// Failed probes sent more than `streak_break` seconds apart aren't one streak.
    ///
    /// An outage begins after `down_after` failures in a row, alike or not. As many
    /// alike change what's wrong from no answer to a refused connection, or back,
    /// within the same outage.
    fn observe(&mut self, sample: &Sample, down_after: u32, streak_break: f64) -> Option<EventKind> {
        let out = matches!(self.status, HostStatus::Down | HostStatus::Refused);
        let status = match sample.outcome {
            Outcome::Pending => return None,
            Outcome::Reply { .. } => {
                self.answered = true;
                self.end_streaks();
                if self.status != HostStatus::Up {
                    self.status = HostStatus::Up;
                    self.status_since = sample.t;
                }
                return out.then_some(EventKind::Up {
                    outage_secs: sample.t - self.outage_since,
                });
            }
            Outcome::Lost(_) => HostStatus::Down,
            Outcome::Refused => {
                self.answered = true;
                HostStatus::Refused
            }
        };
        match self.last_failure {
            Some((last, _)) if sample.t - last > streak_break => self.end_streaks(),
            Some((_, other)) if other != status => self.alike = Streak::default(),
            _ => {}
        }
        self.last_failure = Some((sample.t, status));
        self.failures.add(sample.t);
        self.alike.add(sample.t);

        let down_after = down_after.max(1);
        let refused = status == HostStatus::Refused;
        if out {
            if status == self.status || self.alike.count < down_after {
                return None;
            }
            self.status = status;
            self.status_since = self.alike.start;
            return Some(EventKind::OutageChanged { refused });
        }
        if self.failures.count < down_after {
            return None;
        }
        self.was_up = self.status == HostStatus::Up;
        self.status = status;
        self.status_since = self.failures.start;
        self.outage_since = self.failures.start;
        Some(if refused { EventKind::Refused } else { EventKind::Down })
    }

    /// What failed before says nothing about what fails next.
    fn end_streaks(&mut self) {
        self.failures = Streak::default();
        self.alike = Streak::default();
        self.last_failure = None;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum EventKind {
    /// Stopped answering. The event time is the first lost probe.
    Down,
    /// Refuses connections to its port, which begins an outage as [`EventKind::Down`] does.
    Refused,
    /// Still out, but in the other way: the port refuses connections now where the host
    /// didn't answer before, or the other way around.
    OutageChanged {
        refused: bool,
    },
    /// Answering again after an outage.
    Up {
        outage_secs: f64,
    },
    ResolveFailed(String),
    /// Traffic leaves through another network now (AS numbers; see [`Exit`]).
    /// The event time is when the new network first showed up.
    ExitChanged {
        from: u32,
        to: u32,
    },
    /// At least the loss limit of the last pings got no reply (see [`crate::Limits`]).
    Loss {
        lost: u32,
        pings: u32,
        limit_pct: f32,
    },
    /// The loss has stayed within its limit for as many pings as it's judged over.
    LossEnded {
        limit_pct: f32,
        pings: u32,
    },
    /// The replies to the last pings averaged more than the limit.
    Slow {
        avg_ms: f32,
        pings: u32,
        limit_ms: f32,
    },
    /// Round trips have stayed within their limit for as many pings as they're judged over.
    SlowEnded {
        limit_ms: f32,
        pings: u32,
    },
}

#[derive(Clone, Debug)]
pub struct Event {
    pub at: f64,
    pub host: HostId,
    /// The host's name when this was logged. Renaming the host doesn't change it.
    pub host_name: String,
    /// The host's [address](Host::address) when this was logged.
    pub host_address: String,
    /// The port that's checked, if the host isn't pinged.
    pub port: Option<u16>,
    pub kind: EventKind,
}

/// Everything the UI shows. Read it with [`Monitor::read`].
#[derive(Debug)]
pub struct State {
    pub hosts: Vec<Host>,
    /// Oldest first.
    pub events: Vec<Event>,
    pub settings: ProbeSettings,
    /// Who owns the addresses seen on the way to hosts, and what the networks are called.
    pub networks: Networks,
    /// When a probe was last skipped because too many were out at once.
    pub probes_skipped_at: Option<f64>,
    /// Which events are alerts, for hosts without alerts of their own.
    pub alerts: AlertSettings,
}

impl State {
    pub fn host(&self, id: HostId) -> Option<&Host> {
        self.hosts.iter().find(|h| h.id == id)
    }

    fn host_mut(&mut self, id: HostId) -> Option<&mut Host> {
        self.hosts.iter_mut().find(|h| h.id == id)
    }

    /// How often `host` is probed, as things are now. Ports are checked at the interval
    /// too, but there's a least time between checks, and those that never answered
    /// share a number of tries a second, so the more of them, the longer each waits.
    pub fn interval_of(&self, host: &Host) -> Duration {
        let interval = own_interval(&host.spec, self.settings.interval);
        if !host.takes_turns() {
            return interval;
        }
        let waiting = self.hosts.iter().filter(|h| h.takes_turns()).count();
        interval.max(SILENT_PORT_GAP * waiting as u32)
    }

    /// The alert `event` makes, if it's one for its host.
    fn alert_for(&self, event: &Event) -> Option<Alert> {
        let host = self.host(event.host)?;
        if host.alerts == HostAlerts::Off {
            return None;
        }
        let networks = match event.kind {
            EventKind::Down | EventKind::Refused | EventKind::Up { .. } if self.alerts.outages && host.was_up => None,
            EventKind::ExitChanged { from, to } if self.alerts.switches => {
                Some((self.networks.name(from), self.networks.name(to)))
            }
            // Only logged while the host has limits for them.
            EventKind::Loss { .. }
            | EventKind::LossEnded { .. }
            | EventKind::Slow { .. }
            | EventKind::SlowEnded { .. } => None,
            _ => return None,
        };
        Some(Alert {
            event: event.clone(),
            networks,
        })
    }

    pub(crate) fn push_event(&mut self, event: Event) {
        // Some events are dated back a little (an outage starts at its first lost
        // probe), so insert in time order rather than at the end.
        let at = self.events.partition_point(|e| e.at <= event.at);
        self.events.insert(at, event);
        if self.events.len() > MAX_EVENTS {
            let excess = self.events.len() - MAX_EVENTS;
            self.events.drain(..excess);
        }
    }
}

thread_local! {
    /// Whether this thread holds a read lock on the state (tracked in debug builds).
    static READING: Cell<bool> = const { Cell::new(false) };
}

/// A read lock on the [`State`]. Probes wait while it's held, so keep it short.
///
/// Don't lock the state again while holding one: the second read would wait
/// behind a probe waiting to write, and that probe waits for the first read, so
/// neither moves. Debug builds (and so the tests) stop with a panic instead.
pub struct StateGuard<'a>(RwLockReadGuard<'a, State>);

impl Deref for StateGuard<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.0
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        if cfg!(debug_assertions) {
            READING.set(false);
        }
    }
}

type ChangeFn = Box<dyn Fn() + Send + Sync>;
type AlertFn = Box<dyn Fn(Alert) + Send + Sync>;

pub(crate) struct Shared {
    state: RwLock<State>,
    pub(crate) settings_tx: watch::Sender<ProbeSettings>,
    on_change: RwLock<Option<ChangeFn>>,
    on_alert: RwLock<Option<AlertFn>>,
    /// Time our own timer adds on top of the network round trip (f64 bits, ms).
    overhead_ms: AtomicU64,
    /// Taken by each host's check of its way out, so those run one at a time.
    pub(crate) exit_turn: tokio::sync::Mutex<()>,
    /// The same for hosts that are down, which take their turns apart from the rest.
    pub(crate) down_turn: tokio::sync::Mutex<()>,
    /// Host probes out on the network right now.
    probes_out: AtomicUsize,
    /// Where every host's place in the interval is counted from.
    started: Instant,
    /// Taken in turn by ports that never answered, with when the last turn was due.
    port_turn: tokio::sync::Mutex<Instant>,
}

/// How one host's probes are going, for sharing out the slots.
#[derive(Default)]
struct HostProbes {
    /// Probes still out.
    out: AtomicUsize,
    /// The last probe to finish was answered.
    answered: AtomicBool,
}

impl HostProbes {
    /// Whether the host answers as far as anyone knows: its last probe did, and
    /// none is still out.
    fn answering(&self) -> bool {
        self.answered.load(Ordering::Relaxed) && self.out.load(Ordering::Relaxed) == 0
    }
}

/// A probe out on the network, counted until it's answered or times out.
struct ProbeSlot {
    shared: Arc<Shared>,
    host: Arc<HostProbes>,
}

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        self.shared.probes_out.fetch_sub(1, Ordering::Relaxed);
        self.host.out.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Shared {
    pub(crate) fn new(settings: ProbeSettings) -> Self {
        let started = Instant::now();
        Self {
            state: RwLock::new(State {
                hosts: Vec::new(),
                events: Vec::new(),
                settings,
                networks: Networks::default(),
                probes_skipped_at: None,
                alerts: AlertSettings::default(),
            }),
            settings_tx: watch::Sender::new(settings),
            on_change: RwLock::new(None),
            on_alert: RwLock::new(None),
            overhead_ms: AtomicU64::new(DEFAULT_OVERHEAD_MS.to_bits()),
            exit_turn: tokio::sync::Mutex::new(()),
            down_turn: tokio::sync::Mutex::new(()),
            probes_out: AtomicUsize::new(0),
            started,
            port_turn: tokio::sync::Mutex::new(started),
        }
    }

    /// Wait for a turn among the ports that never answered. They queue in order, and one
    /// whose host is removed meanwhile leaves the queue.
    async fn take_port_turn(&self) {
        let mut last = self.port_turn.lock().await;
        let due = *last + SILENT_PORT_GAP;
        tokio::time::sleep_until(due).await;
        // Timers run a little late: counting from when the turn was due keeps the rate.
        let now = Instant::now();
        *last = if now.duration_since(due) > SILENT_PORT_GAP {
            now
        } else {
            due
        };
    }

    /// Whether the host was ever heard from.
    fn has_answered(&self, id: HostId) -> bool {
        self.read().host(id).is_some_and(|host| host.answered)
    }

    /// Room for one more probe from `host`, or None when too many are out: queued
    /// behind them, it would only fall behind. Only a host that answers gets the
    /// slots above [`MAX_PROBES_OUT_WAITING`].
    fn take_slot(self: &Arc<Self>, host: &Arc<HostProbes>) -> Option<ProbeSlot> {
        let limit = if host.answering() {
            MAX_PROBES_OUT
        } else {
            MAX_PROBES_OUT_WAITING
        };
        self.probes_out
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |out| {
                (out < limit).then_some(out + 1)
            })
            .ok()?;
        host.out.fetch_add(1, Ordering::Relaxed);
        Some(ProbeSlot {
            shared: Arc::clone(self),
            host: Arc::clone(host),
        })
    }

    pub(crate) fn overhead_ms(&self) -> f64 {
        f64::from_bits(self.overhead_ms.load(Ordering::Relaxed))
    }

    pub(crate) fn read(&self) -> StateGuard<'_> {
        if cfg!(debug_assertions) {
            assert!(!READING.get(), "the state is already locked for reading on this thread");
            READING.set(true);
        }
        StateGuard(self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, State> {
        // Waiting to write while this thread reads would wait forever.
        if cfg!(debug_assertions) {
            assert!(!READING.get(), "the state can't be written while this thread reads it");
        }
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn notify(&self) {
        if let Some(on_change) = self.on_change.read().unwrap_or_else(PoisonError::into_inner).as_ref() {
            on_change();
        }
    }

    /// Log an event, and hand it to the alert hook if it's an alert for its host.
    /// The caller holds the write lock, which the hook knows not to take.
    pub(crate) fn log(&self, state: &mut State, event: Event) {
        if let Some(on_alert) = self.on_alert.read().unwrap_or_else(PoisonError::into_inner).as_ref()
            && let Some(alert) = state.alert_for(&event)
        {
            on_alert(alert);
        }
        state.push_event(event);
    }

    fn resolved(&self, id: HostId, addr: IpAddr) -> bool {
        let mut state = self.write();
        let Some(host) = state.host_mut(id) else {
            return false;
        };
        host.addr = Some(addr);
        host.resolve_error = None;
        host.status = HostStatus::Waiting;
        host.status_since = now_secs();
        host.version += 1;
        drop(state);
        self.notify();
        true
    }

    fn resolve_failed(&self, id: HostId, error: String) -> bool {
        let mut state = self.write();
        let Some(host) = state.host_mut(id) else {
            return false;
        };
        let first_failure = host.status != HostStatus::ResolveFailed;
        let now = now_secs();
        host.status = HostStatus::ResolveFailed;
        host.resolve_error = Some(error.clone());
        host.version += 1;
        if first_failure {
            host.status_since = now;
            let event = host.event(now, EventKind::ResolveFailed(error));
            self.log(&mut state, event);
        }
        drop(state);
        self.notify();
        true
    }

    /// Record a probe as sent. Returns its sequence number, or None if the host is gone.
    fn begin_probe(&self, id: HostId, t: f64) -> Option<u64> {
        let mut state = self.write();
        let host = state.host_mut(id)?;
        let seq = host.history.push_pending(t);
        host.history
            .trim(t - RETENTION_SECS, MAX_SAMPLES_PER_HOST, host.next_to_process);
        host.paths.trim(t - RETENTION_SECS);
        host.version += 1;
        Some(seq)
    }

    fn finish_probe(&self, id: HostId, seq: u64, outcome: Outcome, down_after: u32) {
        let mut guard = self.write();
        let state = &mut *guard;
        let usual = state.alerts.limits;
        let Some(interval) = state.host(id).map(|host| state.interval_of(host)) else {
            return;
        };
        let streak_break = (STREAK_BREAK_INTERVALS * interval.as_secs_f64()).max(STREAK_BREAK_MIN_SECS);
        let Some(host) = state.host_mut(id) else {
            return;
        };
        if !host.history.complete(seq, outcome) {
            return;
        }
        host.version += 1;

        let limits = host.alerts.limits(usual);
        let mut events = Vec::new();
        host.next_to_process = host.next_to_process.max(host.history.first_seq());
        while let Some(sample) = host.history.get(host.next_to_process).copied() {
            if sample.outcome == Outcome::Pending {
                break;
            }
            let done = host.next_to_process;
            host.next_to_process += 1;
            let mut kinds = Vec::new();
            if let Some(kind) = host.observe(&sample, down_after, streak_break) {
                match kind {
                    // The outage is the alert now. Once it's over, its lost pings don't
                    // count toward the loss.
                    EventKind::Down | EventKind::Refused => host.watch.reset(),
                    EventKind::Up { .. } => host.watch.restart(done),
                    _ => {}
                }
                kinds.push(kind);
            }
            // Loss is judged at replies, so a host that stops answering raises the
            // outage alert rather than a loss alert just before it.
            if host.status == HostStatus::Up
                && !sample.failed()
                && let Some(limits) = limits
            {
                kinds.extend(host.watch.judge(&host.history, done, limits));
            }
            for kind in kinds {
                let at = match kind {
                    EventKind::Down | EventKind::Refused | EventKind::OutageChanged { .. } => host.status_since,
                    _ => sample.t,
                };
                events.push(host.event(at, kind));
            }
        }
        for event in events {
            self.log(state, event);
        }
        drop(guard);
        self.notify();
    }
}

/// How one ping ended.
fn echo_outcome(reply: &EchoReply, overhead_ms: f64) -> Outcome {
    if reply.status.is_reply() {
        Outcome::Reply {
            rtt_ms: estimate_rtt_ms(reply, overhead_ms),
        }
    } else {
        Outcome::Lost(reply.status)
    }
}

/// How often `spec` is probed at most: at the interval, but a port not too often.
fn own_interval(spec: &TargetSpec, interval: Duration) -> Duration {
    match spec.port {
        Some(_) => interval.max(PORT_INTERVAL_MIN),
        None => interval,
    }
}

/// Best estimate of the round trip from one reply.
///
/// Windows reports whole milliseconds, rounded down, so the true value lies in
/// `[windows_ms, windows_ms + 1)`. Our own timer is finer but also counts the
/// time Windows takes to hand the reply back (measured against loopback), so we
/// subtract that and keep the result inside Windows' bracket.
pub(crate) fn estimate_rtt_ms(reply: &EchoReply, overhead_ms: f64) -> f32 {
    let low = reply.windows_ms as f64;
    (reply.elapsed_ms - overhead_ms).clamp(low, low + 0.999) as f32
}

/// Median of a few loopback round trips: our timer's overhead, since loopback itself takes ~0 ms.
fn measure_overhead_ms() -> Option<f64> {
    let loopback = IpAddr::from([127, 0, 0, 1]);
    let mut samples: Vec<f64> = (0..CALIBRATION_PROBES)
        .filter_map(|_| {
            let reply = icmp::echo(loopback, Duration::from_millis(500), 128, 32);
            std::thread::sleep(Duration::from_millis(10));
            reply.status.is_reply().then_some(reply.elapsed_ms)
        })
        .collect();
    if samples.len() < CALIBRATION_PROBES / 2 {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    Some(samples[samples.len() / 2])
}

async fn calibrate(shared: Arc<Shared>) {
    loop {
        if let Ok(Some(overhead)) = tokio::task::spawn_blocking(measure_overhead_ms).await {
            shared.overhead_ms.store(overhead.to_bits(), Ordering::Relaxed);
        }
        tokio::time::sleep(CALIBRATION_EVERY).await;
    }
}

/// Hosts taken off the list together, for [`Monitor::restore`] to put back as they were.
#[derive(Debug)]
pub struct Removed {
    /// In the order they were listed.
    hosts: Vec<RemovedHost>,
    /// The events that went with them.
    events: Vec<Event>,
}

#[derive(Debug)]
struct RemovedHost {
    /// Its place in the list, before any host was removed.
    place: usize,
    host: Host,
    /// It was being probed. Only a host made for a test isn't.
    probed: bool,
}

impl Removed {
    pub fn len(&self) -> usize {
        self.hosts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }
}

/// Runs the probes and owns the state the UI displays.
pub struct Monitor {
    shared: Arc<Shared>,
    runtime: Option<Runtime>,
    tasks: Mutex<HashMap<HostId, JoinHandle<()>>>,
    next_id: AtomicU64,
}

impl Monitor {
    pub fn new(settings: ProbeSettings) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(BLOCKING_THREADS)
            .thread_name("ferrisping-engine")
            .enable_time()
            .build()
            .expect("failed to start the probe runtime");
        let shared = Arc::new(Shared::new(settings));
        runtime.spawn(calibrate(shared.clone()));
        Self {
            shared,
            runtime: Some(runtime),
            tasks: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    /// The timer overhead currently subtracted from each round trip, in milliseconds.
    pub fn timer_overhead_ms(&self) -> f64 {
        self.shared.overhead_ms()
    }

    /// Called from engine threads whenever something changes (e.g. to request a repaint).
    pub fn set_on_change(&self, on_change: impl Fn() + Send + Sync + 'static) {
        *self.shared.on_change.write().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(on_change));
    }

    /// Called from engine threads with each alert as it's logged. The state is
    /// locked for writing meanwhile, so hand the alert on and don't lock it again.
    pub fn set_on_alert(&self, on_alert: impl Fn(Alert) + Send + Sync + 'static) {
        *self.shared.on_alert.write().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(on_alert));
    }

    /// Which events are alerts, for hosts without alerts of their own. New limits
    /// are judged afresh.
    pub fn set_alerts(&self, alerts: AlertSettings) {
        let mut state = self.shared.write();
        let limits_changed = state.alerts.limits != alerts.limits;
        state.alerts = alerts;
        if limits_changed {
            for host in state.hosts.iter_mut().filter(|h| h.alerts == HostAlerts::Usual) {
                host.watch.reset();
            }
        }
        drop(state);
        self.shared.notify();
    }

    /// Give a host alerts of its own, or the usual ones again.
    pub fn set_host_alerts(&self, id: HostId, alerts: HostAlerts) {
        let mut state = self.shared.write();
        if let Some(host) = state.host_mut(id)
            && host.alerts != alerts
        {
            host.alerts = alerts;
            host.watch.reset();
            host.version += 1;
        }
        drop(state);
        self.shared.notify();
    }

    /// Lock the state for reading. Keep the guard short-lived: probes wait on it.
    /// Never lock it again while holding it (see [`StateGuard`]).
    pub fn read(&self) -> StateGuard<'_> {
        self.shared.read()
    }

    /// Show `name` for a network (by AS number) instead of the one it would get;
    /// `None` goes back to that. Networks with the same name count as one ISP, so a
    /// switch between them isn't reported.
    pub fn set_network_name(&self, asn: u32, name: Option<String>) {
        self.shared.write().networks.set_name(asn, name);
        self.shared.notify();
    }

    /// Find out who runs each public router in `addrs` that isn't known yet, while
    /// network lookups are on, as the route checks do for the routers they find.
    /// The answers land in the state's [`Networks`].
    pub fn look_up_owners(&self, addrs: impl IntoIterator<Item = IpAddr>) {
        let Some(runtime) = self.runtime.as_ref() else { return };
        let wanted: Vec<IpAddr> = {
            let state = self.shared.read();
            if !state.settings.network_lookups {
                return;
            }
            addrs
                .into_iter()
                .filter(|&addr| state.networks.owner_wanted(addr))
                .collect()
        };
        let _runtime = runtime.enter();
        for addr in wanted {
            network::look_up_owner(&self.shared, addr);
        }
    }

    /// For UI tests: change the state directly.
    #[doc(hidden)]
    pub fn edit_for_test(&self, edit: impl FnOnce(&mut State)) {
        edit(&mut self.shared.write());
        self.shared.notify();
    }

    /// For UI tests: a host that is never probed, for the test to fill in.
    #[doc(hidden)]
    pub fn add_for_test(&self, spec: TargetSpec) -> HostId {
        let id = HostId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.shared.write().hosts.push(Host::new(id, spec, now_secs()));
        self.shared.notify();
        id
    }

    pub fn settings(&self) -> ProbeSettings {
        *self.shared.settings_tx.borrow()
    }

    pub fn update_settings(&self, change: impl FnOnce(&mut ProbeSettings)) {
        let mut settings = self.settings();
        change(&mut settings);
        let mut state = self.shared.write();
        state.settings = settings;
        if !settings.network_lookups {
            // Nothing keeps a host's way out up to date now. A check still out when
            // this changed finds lookups off, and keeps what it saw to itself.
            for host in &mut state.hosts {
                host.exit = None;
            }
        }
        drop(state);
        self.shared.settings_tx.send_replace(settings);
        self.shared.notify();
    }

    pub fn add(&self, spec: TargetSpec) -> HostId {
        let id = HostId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.shared.write().hosts.push(Host::new(id, spec.clone(), now_secs()));
        self.probe(id, spec, None);
        self.shared.notify();
        id
    }

    /// Start probing a listed host, at `addr` if its address is known already.
    fn probe(&self, id: HostId, spec: TargetSpec, addr: Option<IpAddr>) {
        let runtime = self.runtime.as_ref().expect("monitor is running");
        let task = runtime.spawn(run_host(self.shared.clone(), id, spec, addr));
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, task);
    }

    pub fn remove(&self, id: HostId) {
        if let Some(task) = self.tasks.lock().unwrap_or_else(PoisonError::into_inner).remove(&id) {
            task.abort();
        }
        self.shared.write().hosts.retain(|h| h.id != id);
        self.shared.notify();
    }

    /// Remove several hosts at once, in a way [`Monitor::restore`] can undo. The events
    /// of those that [never answered](Host::never_answered) go too: they only say that
    /// no one is there. What the others did stays logged, as when a host is removed alone.
    pub fn remove_all(&self, ids: &[HostId]) -> Removed {
        let ids: HashSet<HostId> = ids.iter().copied().collect();
        let mut probed = HashSet::new();
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        for &id in &ids {
            if let Some(task) = tasks.remove(&id) {
                task.abort();
                probed.insert(id);
            }
        }
        drop(tasks);

        let mut state = self.shared.write();
        let listed = state.hosts.iter().enumerate();
        let places: Vec<usize> = listed.filter(|(_, h)| ids.contains(&h.id)).map(|(i, _)| i).collect();
        let gone = state.hosts.extract_if(.., |h| ids.contains(&h.id));
        let hosts: Vec<RemovedHost> = places
            .into_iter()
            .zip(gone)
            .map(|(place, mut host)| {
                host.drop_unfinished();
                RemovedHost {
                    place,
                    probed: probed.contains(&host.id),
                    host,
                }
            })
            .collect();
        let silent: HashSet<HostId> = (hosts.iter().map(|r| &r.host))
            .filter(|h| h.never_answered())
            .map(|h| h.id)
            .collect();
        let events = state.events.extract_if(.., |e| silent.contains(&e.host)).collect();
        drop(state);
        self.shared.notify();
        Removed { hosts, events }
    }

    /// Put hosts back where they were, with their graphs, alerts and events, and go on
    /// probing them. One that was added again in the meantime stays as it is now.
    pub fn restore(&self, removed: Removed) {
        let mut probe = Vec::new();
        let mut state = self.shared.write();
        for RemovedHost {
            place,
            mut host,
            probed,
        } in removed.hosts
        {
            if state.hosts.iter().any(|h| h.spec.same_host(&host.spec)) {
                continue;
            }
            // Lookups may have been turned off since: see `update_settings`.
            if !state.settings.network_lookups {
                host.exit = None;
            }
            host.version += 1;
            if probed {
                probe.push((host.id, host.spec.clone(), host.addr));
            }
            let place = place.min(state.hosts.len());
            state.hosts.insert(place, host);
        }
        for event in removed.events {
            if state.host(event.host).is_some() {
                state.push_event(event);
            }
        }
        drop(state);
        for (id, spec, addr) in probe {
            self.probe(id, spec, addr);
        }
        self.shared.notify();
    }

    /// Show `label` for a host instead of its address, or the address again with
    /// `None`. Spaces are tidied as in the add box. The host keeps its samples, and
    /// events already logged keep the name they have.
    pub fn set_label(&self, id: HostId, label: Option<String>) {
        let label = label
            .map(|label| label.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|label| !label.is_empty());
        if let Some(host) = self.shared.write().host_mut(id) {
            host.spec.label = label;
            host.version += 1;
        }
        self.shared.notify();
    }

    /// Move a host to another position in the list.
    pub fn move_host(&self, id: HostId, to_index: usize) {
        let mut state = self.shared.write();
        if let Some(from) = state.hosts.iter().position(|h| h.id == id) {
            let host = state.hosts.remove(from);
            let to_index = to_index.min(state.hosts.len());
            state.hosts.insert(to_index, host);
        }
        drop(state);
        self.shared.notify();
    }

    /// Trace the route to `target` until the returned [`Trace`] is dropped.
    pub fn trace(&self, target: IpAddr, settings: TraceSettings) -> Trace {
        let runtime = self.runtime.as_ref().expect("monitor is running");
        Trace::start(runtime, self.shared.clone(), target, settings)
    }

    /// For UI tests: a route that is never probed, filled in with [`Trace::record_for_test`].
    #[doc(hidden)]
    pub fn trace_for_test(&self, target: IpAddr) -> Trace {
        let runtime = self.runtime.as_ref().expect("monitor is running");
        Trace::idle(runtime, self.shared.clone(), target)
    }

    /// Forget all samples and events; hosts keep being probed. Each host's current
    /// way out is kept, but not its earlier switches.
    pub fn clear_history(&self) {
        let mut state = self.shared.write();
        for host in &mut state.hosts {
            host.history.clear();
            host.next_to_process = host.history.next_seq();
            host.end_streaks();
            host.watch.restart(host.next_to_process);
            host.exit_changes.clear();
            host.paths.clear();
            host.version += 1;
        }
        state.events.clear();
        drop(state);
        self.shared.notify();
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // Don't wait for probes that are still blocked on their timeout.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Probe a host, or check its port, until it's removed. Its address is looked up first,
/// unless it's `known` from before the host was removed and put back.
async fn run_host(shared: Arc<Shared>, id: HostId, spec: TargetSpec, known: Option<IpAddr>) {
    let mut settings = shared.settings_tx.subscribe();

    let addr = match known {
        Some(addr) => addr,
        None => loop {
            match resolve(&spec).await {
                Ok(addr) => {
                    if !shared.resolved(id, addr) {
                        return;
                    }
                    break addr;
                }
                Err(error) => {
                    if !shared.resolve_failed(id, error) {
                        return;
                    }
                    tokio::time::sleep(RESOLVE_RETRY).await;
                }
            }
        },
    };
    // Follow which network the traffic leaves through, for as long as this host is pinged.
    let _exit_watch = (spec.port.is_none()).then(|| AbortOnDrop(tokio::spawn(exit::watch(shared.clone(), id, addr))));

    // Hosts that don't answer get fewer slots.
    let probes = Arc::new(HostProbes::default());
    let mut last_sent: Option<Instant> = None;
    // When to try again after a probe was skipped.
    let mut retry: Option<Instant> = None;
    loop {
        let s = *settings.borrow_and_update();
        if s.paused {
            if settings.changed().await.is_err() {
                return;
            }
            last_sent = None;
            retry = None;
            continue;
        }
        let interval = own_interval(&spec, s.interval);
        // The first probe goes at once. After it each host keeps a place of its own
        // in the interval, so a subnet's probes don't all go out in the same instant.
        // A port isn't checked sooner to get there, but for a hair that rounding may take.
        let least = match spec.port {
            Some(_) => interval.saturating_sub(Duration::from_millis(1)),
            None => interval / 2,
        };
        let due = retry.unwrap_or_else(|| {
            last_sent.map_or_else(Instant::now, |last| {
                next_turn(shared.started, last, interval, least, id)
            })
        });
        tokio::select! {
            _ = tokio::time::sleep_until(due) => {}
            changed = settings.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        }
        // A port that never answered waits for its turn among the others like it.
        let takes_turns = spec.port.is_some() && !shared.has_answered(id);
        if takes_turns {
            tokio::select! {
                _ = shared.take_port_turn() => {}
                changed = settings.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
            }
        }
        // Keep a steady cadence, but after a long stall (laptop sleep) start fresh
        // instead of firing a burst of catch-up probes.
        let now = Instant::now();
        let late = takes_turns || now.duration_since(due) > interval;
        last_sent = Some(if late { now } else { due });
        retry = None;

        let t = crate::now_secs();
        // Too many probes out (lots of hosts that don't answer, at a short
        // interval): skip this one rather than queue it and fall behind.
        let Some(slot) = shared.take_slot(&probes) else {
            shared.write().probes_skipped_at = Some(t);
            retry = Some(now + interval / SKIPPED_RETRY_DIVISOR);
            continue;
        };
        let Some(seq) = shared.begin_probe(id, t) else {
            return;
        };
        let task_shared = shared.clone();
        let task_probes = Arc::clone(&probes);
        let (port, overhead_ms) = (spec.port, shared.overhead_ms());
        // A probe already sent runs to its end even if the host is removed:
        // Windows can't take it back, and finish_probe drops what it brings.
        tokio::spawn(async move {
            let probe = tokio::task::spawn_blocking(move || {
                // The slot is given back once Windows returns, answered or not.
                let _slot = slot;
                match port {
                    Some(port) => tcp::check(SocketAddr::new(addr, port), s.timeout),
                    None => echo_outcome(&icmp::echo(addr, s.timeout, s.ttl, s.payload_len), overhead_ms),
                }
            });
            // Every probe gets an outcome: the samples after it wait for this one.
            let outcome = probe.await.unwrap_or(Outcome::Lost(icmp::GENERAL_FAILURE));
            let answered = matches!(outcome, Outcome::Reply { .. } | Outcome::Refused);
            task_probes.answered.store(answered, Ordering::Relaxed);
            task_shared.finish_probe(id, seq, outcome, s.down_after);
        });
    }
}

/// When a host that last probed at `last` probes next: at its own place in the
/// interval, at the `least` time after `last` or up to an interval later. From then
/// on its turns are an interval apart.
fn next_turn(started: Instant, last: Instant, interval: Duration, least: Duration, id: HostId) -> Instant {
    let interval_secs = interval.as_secs_f64();
    if interval_secs <= 0.0 {
        return last;
    }
    // Multiples of the golden ratio land evenly, however many hosts there are.
    let place = (id.0 as f64 * 0.618_033_988_749_895).fract() * interval_secs;
    let earliest = (last + least).saturating_duration_since(started).as_secs_f64();
    let turns = ((earliest - place) / interval_secs).ceil();
    started + Duration::from_secs_f64((turns * interval_secs + place).max(0.0))
}

/// Aborts a task when dropped, so it lives only as long as whatever holds this.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn resolve(spec: &TargetSpec) -> Result<IpAddr, String> {
    // A range, block or port left as typed would only fail as a name, less helpfully.
    if let Some(problem) = target::problem(&spec.host) {
        return Err(problem);
    }
    let host = spec.host.trim_start_matches('[').trim_end_matches(']').to_string();
    let family = spec.family;
    // An address needs no lookup, but it still has to be of the family asked for.
    if let Ok(ip) = host.parse::<IpAddr>() {
        return pick(family, &[ip]);
    }
    tokio::task::spawn_blocking(move || {
        let addrs = (host.as_str(), 0u16)
            .to_socket_addrs()
            .map_err(|e| without_os_error(&e.to_string()))?;
        let ips: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
        pick(family, &ips)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The address to probe out of a host's addresses: one of `family`, and IPv4 when
/// either will do.
fn pick(family: Family, ips: &[IpAddr]) -> Result<IpAddr, String> {
    let pick = match family {
        Family::V4 => ips.iter().find(|ip| ip.is_ipv4()),
        Family::V6 => ips.iter().find(|ip| ip.is_ipv6()),
        Family::Any => ips.iter().find(|ip| ip.is_ipv4()).or(ips.first()),
    };
    pick.copied().ok_or_else(|| match family {
        Family::V4 => "No IPv4 address".to_string(),
        Family::V6 => "No IPv6 address".to_string(),
        Family::Any => "No address".to_string(),
    })
}

/// "No such host is known. (os error 11001)" -> "No such host is known."
fn without_os_error(message: &str) -> String {
    match message.find(" (os error") {
        Some(i) => message[..i].to_string(),
        None => message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::Limits;
    use crate::icmp::EchoStatus;

    fn reply(status: EchoStatus) -> Outcome {
        match status {
            EchoStatus::Reply => Outcome::Reply { rtt_ms: 5.0 },
            lost => Outcome::Lost(lost),
        }
    }

    fn shared_with_host() -> (Shared, HostId) {
        let shared = Shared::new(ProbeSettings::default());
        let id = HostId(1);
        shared
            .write()
            .hosts
            .push(Host::new(id, TargetSpec::new("10.0.0.1"), 0.0));
        (shared, id)
    }

    #[tokio::test]
    async fn an_address_must_match_the_family_asked_for() {
        async fn resolve_text(text: &str) -> Result<IpAddr, String> {
            resolve(&crate::parse_targets(text)[0]).await
        }
        assert_eq!(resolve_text("1.1.1.1").await, Ok("1.1.1.1".parse().unwrap()));
        assert_eq!(resolve_text("ipv4:1.1.1.1").await, Ok("1.1.1.1".parse().unwrap()));
        assert_eq!(resolve_text("ipv6:1.1.1.1").await, Err("No IPv6 address".to_string()));
        assert_eq!(resolve_text("ipv4:::1").await, Err("No IPv4 address".to_string()));
        assert_eq!(resolve_text("ipv6:[::1]").await, Ok("::1".parse().unwrap()));
        assert_eq!(
            resolve_text("10.0.0.0/16").await,
            Err("Too many addresses: the biggest block is a /24".to_string())
        );
        assert_eq!(resolve_text("[::1]:443").await, Ok("::1".parse().unwrap()));
        assert_eq!(
            resolve_text("127.0.0.1:https").await,
            Err("A port is a number from 1 to 65535".to_string())
        );
    }

    #[test]
    fn estimate_stays_inside_windows_bracket() {
        let at = |windows_ms, elapsed_ms| EchoReply {
            status: EchoStatus::Reply,
            from: None,
            elapsed_ms,
            windows_ms,
        };
        assert_eq!(estimate_rtt_ms(&at(45, 45.8), 0.5), 45.3);
        assert_eq!(estimate_rtt_ms(&at(45, 45.2), 0.5), 45.0);
        assert!((estimate_rtt_ms(&at(1, 3.1), 0.5) - 1.999).abs() < 1e-6);
        assert!((estimate_rtt_ms(&at(0, 0.9), 0.6) - 0.3).abs() < 1e-6);
    }

    #[test]
    fn goes_down_after_streak_and_reports_outage_length() {
        let (shared, id) = shared_with_host();
        for (t, status) in [
            (1.0, EchoStatus::Reply),
            (2.0, EchoStatus::TimedOut),
            (3.0, EchoStatus::TimedOut),
            (4.0, EchoStatus::TimedOut),
            (5.0, EchoStatus::TimedOut),
            (6.0, EchoStatus::Reply),
        ] {
            let seq = shared.begin_probe(id, t).unwrap();
            shared.finish_probe(id, seq, reply(status), 3);
        }
        let state = shared.state.read().unwrap();
        let kinds: Vec<_> = state.events.iter().map(|e| (e.at, e.kind.clone())).collect();
        assert_eq!(
            kinds,
            [(2.0, EventKind::Down), (6.0, EventKind::Up { outage_secs: 4.0 })]
        );
        assert_eq!(state.hosts[0].status, HostStatus::Up);
    }

    #[test]
    fn probes_out_are_capped_and_hosts_that_dont_answer_wait_first() {
        let shared = Arc::new(Shared::new(ProbeSettings::default()));
        let silent = || Arc::new(HostProbes::default());
        let answering = || {
            let host = silent();
            host.answered.store(true, Ordering::Relaxed);
            host
        };
        // Hosts that haven't answered are held back first, each with nothing else
        // out, as when a subnet of unused addresses is probed slower than its timeout.
        let mut slots: Vec<ProbeSlot> = std::iter::from_fn(|| shared.take_slot(&silent())).collect();
        assert_eq!(slots.len(), MAX_PROBES_OUT_WAITING);
        // So is one that answered last time while its next probe is still out.
        let slow = answering();
        slots.extend(shared.take_slot(&slow));
        assert!(shared.take_slot(&slow).is_none());
        // Hosts that answer still get a slot, up to the overall cap.
        slots.extend(std::iter::from_fn(|| shared.take_slot(&answering())));
        assert_eq!(slots.len(), MAX_PROBES_OUT);
        assert!(shared.take_slot(&answering()).is_none());
        // Each probe gives its slot back when it ends.
        slots.pop();
        assert!(shared.take_slot(&answering()).is_some());
        drop(slots);
        assert_eq!(shared.probes_out.load(Ordering::Relaxed), 0);
        assert_eq!(slow.out.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_loss_streak_doesnt_carry_across_a_long_gap() {
        let (shared, id) = shared_with_host();
        // One ping lost as the laptop goes to sleep, two more as it wakes hours later.
        for (t, status) in [
            (1.0, EchoStatus::Reply),
            (2.0, EchoStatus::TimedOut),
            (30_000.0, EchoStatus::TimedOut),
            (30_001.0, EchoStatus::TimedOut),
            (30_002.0, EchoStatus::Reply),
        ] {
            let seq = shared.begin_probe(id, t).unwrap();
            shared.finish_probe(id, seq, reply(status), 3);
        }
        assert!(shared.state.read().unwrap().events.is_empty());
        // Three in a row after the gap are an outage, dated from the first of them.
        for (t, status) in [
            (40_000.0, EchoStatus::TimedOut),
            (40_001.0, EchoStatus::TimedOut),
            (40_002.0, EchoStatus::TimedOut),
        ] {
            let seq = shared.begin_probe(id, t).unwrap();
            shared.finish_probe(id, seq, reply(status), 3);
        }
        let state = shared.state.read().unwrap();
        let kinds: Vec<_> = state.events.iter().map(|e| (e.at, e.kind.clone())).collect();
        assert_eq!(kinds, [(40_000.0, EventKind::Down)]);
    }

    #[test]
    fn hosts_keep_places_of_their_own_in_the_interval() {
        let started = Instant::now();
        let interval = Duration::from_secs(1);
        let secs = |at: Instant| at.duration_since(started).as_secs_f64();
        let mut places = Vec::new();
        for id in 1..=254 {
            let first = started + Duration::from_millis(100);
            let second = next_turn(started, first, interval, interval / 2, HostId(id));
            let gap = secs(second) - secs(first);
            assert!(
                (0.5..=1.5).contains(&gap),
                "host {id} waits {gap} s for its second ping"
            );
            // From then on, exactly an interval apart.
            let third = next_turn(started, second, interval, interval / 2, HostId(id));
            assert!((secs(third) - secs(second) - 1.0).abs() < 1e-6);
            places.push(secs(second).fract());
        }
        // A /24's probes are spread out: no tenth of the interval gets many more
        // than a tenth of them.
        for tenth in 0..10 {
            let (from, to) = (f64::from(tenth) / 10.0, f64::from(tenth + 1) / 10.0);
            let here = places.iter().filter(|&&p| p >= from && p < to).count();
            assert!((20..=31).contains(&here), "{here} hosts probe in tenth {tenth}");
        }
    }

    #[test]
    fn turning_lookups_off_drops_each_hosts_way_out() {
        let monitor = Monitor::new(ProbeSettings::default());
        let id = monitor.add_for_test(TargetSpec::new("10.0.0.1"));
        let exit = Exit {
            asn: 3356,
            router: IpAddr::from([4, 69, 0, 1]),
            hop: 3,
            since: 0.0,
            seen: 0.0,
        };
        monitor.edit_for_test(|state| state.hosts[0].exit = Some(exit));
        let has_exit = || monitor.read().host(id).is_some_and(|host| host.exit.is_some());
        monitor.update_settings(|s| s.interval = Duration::from_secs(2));
        assert!(has_exit(), "other changes keep it");
        monitor.update_settings(|s| s.network_lookups = false);
        assert!(!has_exit());
    }

    /// Sends a probe a second for each status, starting at `t0`, and finishes each one.
    fn probe_all(shared: &Shared, id: HostId, t0: f64, statuses: impl IntoIterator<Item = EchoStatus>) {
        for (i, status) in statuses.into_iter().enumerate() {
            let seq = shared.begin_probe(id, t0 + i as f64).unwrap();
            shared.finish_probe(id, seq, reply(status), 3);
        }
    }

    /// What the alert hook hears, from now on.
    fn listen(shared: &Shared) -> Arc<Mutex<Vec<EventKind>>> {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&heard);
        *shared.on_alert.write().unwrap() = Some(Box::new(move |alert: Alert| {
            sink.lock().unwrap().push(alert.event.kind);
        }));
        heard
    }

    fn logged(shared: &Shared) -> Vec<(f64, EventKind)> {
        shared.read().events.iter().map(|e| (e.at, e.kind.clone())).collect()
    }

    #[test]
    fn outages_are_alerts_unless_turned_off() {
        let (shared, id) = shared_with_host();
        let heard = listen(&shared);
        let outage = [
            EchoStatus::Reply,
            EchoStatus::TimedOut,
            EchoStatus::TimedOut,
            EchoStatus::TimedOut,
            EchoStatus::Reply,
        ];
        probe_all(&shared, id, 0.0, outage);
        assert_eq!(
            *heard.lock().unwrap(),
            [EventKind::Down, EventKind::Up { outage_secs: 3.0 }]
        );

        heard.lock().unwrap().clear();
        shared.write().hosts[0].alerts = HostAlerts::Off;
        probe_all(&shared, id, 10.0, outage);
        shared.write().hosts[0].alerts = HostAlerts::Usual;
        shared.write().alerts.outages = false;
        probe_all(&shared, id, 20.0, outage);
        assert!(heard.lock().unwrap().is_empty(), "{:?}", heard.lock().unwrap());
        assert_eq!(logged(&shared).len(), 6, "every outage is logged all the same");
    }

    #[test]
    fn a_host_that_never_answered_raises_no_outage_alert() {
        let (shared, id) = shared_with_host();
        let heard = listen(&shared);
        // An unused address, say: it goes down without having stopped answering, and
        // its first reply ends no outage anyone was told about.
        probe_all(&shared, id, 0.0, [EchoStatus::TimedOut; 4]);
        probe_all(&shared, id, 4.0, [EchoStatus::Reply]);
        assert!(heard.lock().unwrap().is_empty(), "{:?}", heard.lock().unwrap());
        assert_eq!(logged(&shared).len(), 2, "both are logged all the same");

        // Once it has answered, an outage is an alert.
        let outage = [
            EchoStatus::TimedOut,
            EchoStatus::TimedOut,
            EchoStatus::TimedOut,
            EchoStatus::Reply,
        ];
        probe_all(&shared, id, 5.0, outage);
        assert_eq!(
            *heard.lock().unwrap(),
            [EventKind::Down, EventKind::Up { outage_secs: 3.0 }]
        );
    }

    #[test]
    fn alerts_name_a_renamed_host_by_its_new_name() {
        let monitor = Monitor::new(ProbeSettings::default());
        let id = monitor.add_for_test(TargetSpec::new("10.0.0.1"));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&heard);
        monitor.set_on_alert(move |alert| {
            let Event {
                host_name,
                host_address,
                ..
            } = alert.event;
            sink.lock().unwrap().push((host_name, host_address));
        });
        probe_all(&monitor.shared, id, 0.0, [EchoStatus::Reply]);
        monitor.set_label(id, Some("Office edge".into()));
        probe_all(&monitor.shared, id, 1.0, [EchoStatus::TimedOut; 3]);
        assert_eq!(
            *heard.lock().unwrap(),
            [("Office edge".to_string(), "10.0.0.1".to_string())]
        );
    }

    #[test]
    fn scattered_loss_is_an_alert_until_it_has_stayed_away() {
        let (shared, id) = shared_with_host();
        let heard = listen(&shared);
        // The usual limit would let this host be; its own doesn't.
        shared.write().alerts.limits = Limits {
            pings: 10,
            loss_pct: Some(50.0),
            slow_ms: None,
        };
        shared.write().hosts[0].alerts = HostAlerts::Own(Limits {
            pings: 10,
            loss_pct: Some(20.0),
            slow_ms: None,
        });
        let mut statuses = vec![EchoStatus::Reply; 10];
        statuses.extend([
            EchoStatus::TimedOut,
            EchoStatus::Reply,
            EchoStatus::TimedOut,
            EchoStatus::Reply,
        ]);
        statuses.extend([EchoStatus::Reply; 30]);
        probe_all(&shared, id, 0.0, statuses);
        // The alert comes at the reply after the second loss. The first loss leaves
        // the window at ping 20, and the alert ends after ten replies within the limit.
        let loss = EventKind::Loss {
            lost: 2,
            pings: 10,
            limit_pct: 20.0,
        };
        let ended = EventKind::LossEnded {
            limit_pct: 20.0,
            pings: 10,
        };
        assert_eq!(logged(&shared), [(13.0, loss.clone()), (29.0, ended.clone())]);
        assert_eq!(*heard.lock().unwrap(), [loss, ended]);
    }

    #[test]
    fn an_outage_is_its_own_alert_and_its_loss_is_forgotten() {
        let (shared, id) = shared_with_host();
        shared.write().alerts.limits = Limits {
            pings: 5,
            loss_pct: Some(40.0),
            slow_ms: None,
        };
        // Two lost pings would be over the limit, but the host was going down.
        let mut statuses = vec![EchoStatus::Reply; 5];
        statuses.extend([EchoStatus::TimedOut; 6]);
        statuses.extend([EchoStatus::Reply; 10]);
        probe_all(&shared, id, 0.0, statuses);
        assert_eq!(
            logged(&shared),
            [(5.0, EventKind::Down), (11.0, EventKind::Up { outage_secs: 6.0 })]
        );
    }

    #[test]
    fn a_renamed_host_keeps_its_samples_and_its_events_their_names() {
        let monitor = Monitor::new(ProbeSettings::default());
        let id = monitor.add_for_test(TargetSpec::new("10.0.0.1"));
        let probe = |t: f64, status| {
            let seq = monitor.shared.begin_probe(id, t).unwrap();
            monitor.shared.finish_probe(id, seq, reply(status), 1);
        };
        probe(1.0, EchoStatus::TimedOut);
        monitor.set_label(id, Some("  Office   edge ".into()));
        probe(2.0, EchoStatus::Reply);
        {
            let state = monitor.read();
            let host = state.host(id).unwrap();
            assert_eq!(host.name(), "Office edge", "spaces are tidied");
            assert_eq!(host.history.len(), 2);
            let logged: Vec<_> = state
                .events
                .iter()
                .map(|e| (e.host_name.as_str(), e.host_address.as_str()))
                .collect();
            assert_eq!(logged, [("10.0.0.1", "10.0.0.1"), ("Office edge", "10.0.0.1")]);
        }
        monitor.set_label(id, Some(" ".into()));
        assert_eq!(
            monitor.read().host(id).unwrap().spec.label,
            None,
            "a blank name is none"
        );
    }

    #[test]
    fn short_loss_is_not_an_outage() {
        let (shared, id) = shared_with_host();
        for (t, status) in [
            (1.0, EchoStatus::Reply),
            (2.0, EchoStatus::TimedOut),
            (3.0, EchoStatus::TimedOut),
            (4.0, EchoStatus::Reply),
        ] {
            let seq = shared.begin_probe(id, t).unwrap();
            shared.finish_probe(id, seq, reply(status), 3);
        }
        assert!(shared.state.read().unwrap().events.is_empty());
    }

    /// A monitor with these hosts, none of them probed.
    fn monitor_with(hosts: &[&str]) -> (Monitor, Vec<HostId>) {
        let monitor = Monitor::new(ProbeSettings::default());
        let ids = hosts
            .iter()
            .map(|h| monitor.add_for_test(TargetSpec::new(*h)))
            .collect();
        (monitor, ids)
    }

    fn listed(monitor: &Monitor) -> Vec<String> {
        monitor.read().hosts.iter().map(|h| h.spec.host.clone()).collect()
    }

    #[test]
    fn only_a_host_that_never_replied_never_answered() {
        let (monitor, ids) = monitor_with(&["10.0.0.1", "10.0.0.2", "10.0.0.3"]);
        let never_answered = || -> Vec<bool> { monitor.read().hosts.iter().map(Host::never_answered).collect() };
        probe_all(&monitor.shared, ids[0], 0.0, [EchoStatus::TimedOut; 2]);
        assert_eq!(never_answered(), [false; 3], "not until it counts as down");
        probe_all(&monitor.shared, ids[0], 2.0, [EchoStatus::TimedOut]);
        probe_all(&monitor.shared, ids[1], 0.0, [EchoStatus::Reply]);
        probe_all(&monitor.shared, ids[1], 1.0, [EchoStatus::TimedOut; 3]);
        assert_eq!(monitor.read().hosts[1].status, HostStatus::Down);
        assert_eq!(never_answered(), [true, false, false]);

        // Clearing the graphs doesn't make a host that went down one that never answered.
        monitor.clear_history();
        assert_eq!(never_answered(), [true, false, false]);
        probe_all(&monitor.shared, ids[0], 9.0, [EchoStatus::Reply]);
        assert_eq!(never_answered(), [false; 3]);
    }

    #[test]
    fn hosts_removed_together_come_back_as_they_were() {
        let (monitor, ids) = monitor_with(&["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4"]);
        let shared = &monitor.shared;
        monitor.set_label(ids[1], Some("Printer".into()));
        monitor.set_host_alerts(ids[1], HostAlerts::Off);
        for &id in &ids[1..3] {
            probe_all(shared, id, 0.0, [EchoStatus::Reply; 3]);
        }
        probe_all(shared, ids[0], 0.0, [EchoStatus::TimedOut; 3]);
        probe_all(shared, ids[2], 3.0, [EchoStatus::TimedOut; 3]);
        let before = logged(shared);
        assert_eq!(before.len(), 2);

        let removed = monitor.remove_all(&[ids[2], ids[0], ids[1]]);
        assert_eq!(removed.len(), 3);
        assert_eq!(listed(&monitor), ["10.0.0.4"]);
        assert_eq!(
            logged(shared),
            [(3.0, EventKind::Down)],
            "only the event of the host that never answered goes"
        );
        // Another host is added before they're back.
        monitor.add_for_test(TargetSpec::new("10.0.0.9"));

        monitor.restore(removed);
        assert_eq!(
            listed(&monitor),
            ["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4", "10.0.0.9"]
        );
        assert_eq!(logged(shared), before);
        let state = monitor.read();
        let ids_now: Vec<HostId> = state.hosts[..4].iter().map(|h| h.id).collect();
        assert_eq!(ids_now, ids);
        assert_eq!(
            (&*state.hosts[1].name(), state.hosts[1].alerts),
            ("Printer", HostAlerts::Off)
        );
        assert_eq!(
            (state.hosts[1].status, state.hosts[1].history.len()),
            (HostStatus::Up, 3)
        );
        assert_eq!(
            (state.hosts[2].status, state.hosts[2].history.len()),
            (HostStatus::Down, 6)
        );
        assert!(!state.hosts[2].never_answered(), "it did answer, before it was removed");
    }

    #[test]
    fn probes_out_when_a_host_is_removed_dont_hold_it_up_once_its_back() {
        let (monitor, ids) = monitor_with(&["10.0.0.1"]);
        let (shared, id) = (&monitor.shared, ids[0]);
        probe_all(shared, id, 0.0, [EchoStatus::Reply; 2]);
        let out: Vec<u64> = (2..4).map(|t| shared.begin_probe(id, f64::from(t)).unwrap()).collect();
        let removed = monitor.remove_all(&ids);
        // One finishes while the host is gone, and the other just after it's back.
        shared.finish_probe(id, out[0], reply(EchoStatus::TimedOut), 3);
        monitor.restore(removed);
        shared.finish_probe(id, out[1], reply(EchoStatus::TimedOut), 3);
        assert_eq!(monitor.read().hosts[0].history.len(), 2, "neither counts");

        // An outage from here on is noticed, and so is its end.
        probe_all(shared, id, 10.0, [EchoStatus::TimedOut; 3]);
        assert_eq!(monitor.read().hosts[0].status, HostStatus::Down);
        probe_all(shared, id, 13.0, [EchoStatus::Reply]);
        assert_eq!(
            logged(shared),
            [(10.0, EventKind::Down), (13.0, EventKind::Up { outage_secs: 3.0 })]
        );
    }

    #[test]
    fn a_host_added_again_meanwhile_is_not_listed_twice() {
        let (monitor, ids) = monitor_with(&["10.0.0.1", "10.0.0.2"]);
        probe_all(&monitor.shared, ids[0], 0.0, [EchoStatus::TimedOut; 3]);
        let removed = monitor.remove_all(&ids);
        let again = monitor.add_for_test(TargetSpec::new("10.0.0.1"));
        monitor.restore(removed);
        assert_eq!(listed(&monitor), ["10.0.0.1", "10.0.0.2"]);
        assert_eq!(monitor.read().hosts[0].id, again);
        assert!(logged(&monitor.shared).is_empty(), "nor are the old one's events");
    }

    #[test]
    fn a_host_put_back_is_probed_again() {
        let monitor = Monitor::new(ProbeSettings {
            interval: Duration::from_millis(100),
            network_lookups: false,
            ..ProbeSettings::default()
        });
        let id = monitor.add(TargetSpec::new("127.0.0.1"));
        let replies = |at_least: usize| {
            for _ in 0..200 {
                let state = monitor.read();
                let host = state.host(id).expect("the host is listed");
                if host.status == HostStatus::Up && host.history.len() >= at_least {
                    return;
                }
                drop(state);
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("no reply from loopback");
        };
        replies(1);
        let removed = monitor.remove_all(&[id]);
        let kept = removed.hosts[0].host.history.len();
        std::thread::sleep(Duration::from_millis(300));
        monitor.restore(removed);
        assert_eq!(
            monitor.read().hosts[0].status,
            HostStatus::Up,
            "it goes on where it was"
        );
        replies(kept + 3);
    }

    #[test]
    fn events_stay_in_time_order() {
        let (shared, id) = shared_with_host();
        let mut state = shared.write();
        for at in [1.0, 5.0, 3.0, 5.0] {
            state.push_event(Event {
                at,
                host: id,
                host_name: "host".into(),
                host_address: "10.0.0.1".into(),
                port: None,
                kind: EventKind::Down,
            });
        }
        let times: Vec<f64> = state.events.iter().map(|e| e.at).collect();
        assert_eq!(times, [1.0, 3.0, 5.0, 5.0]);
    }

    const OPEN: Outcome = Outcome::Reply { rtt_ms: 1.0 };
    const SILENT: Outcome = Outcome::Lost(EchoStatus::TimedOut);
    const REFUSED: Outcome = Outcome::Refused;

    fn shared_with_port() -> (Shared, HostId) {
        let (shared, id) = shared_with_host();
        let mut state = shared.write();
        state.hosts[0].spec = crate::parse_targets("10.0.0.1:443").remove(0);
        state.hosts[0].addr = Some(IpAddr::from([10, 0, 0, 1]));
        drop(state);
        (shared, id)
    }

    /// Checks a port every two seconds from `t0` on, with these outcomes.
    fn check_all(shared: &Shared, id: HostId, t0: f64, outcomes: impl IntoIterator<Item = Outcome>) {
        for (i, outcome) in outcomes.into_iter().enumerate() {
            let seq = shared.begin_probe(id, t0 + 2.0 * i as f64).unwrap();
            shared.finish_probe(id, seq, outcome, 3);
        }
    }

    #[test]
    fn a_restart_seen_at_a_port_is_one_outage_with_each_change_logged() {
        let (shared, id) = shared_with_port();
        let heard = listen(&shared);
        // The service stops, the server goes away and comes back, and then the service does.
        let restart = [OPEN; 2]
            .into_iter()
            .chain([REFUSED; 3])
            .chain([SILENT; 4])
            .chain([REFUSED; 5]);
        check_all(&shared, id, 0.0, restart);
        {
            let state = shared.read();
            let host = &state.hosts[0];
            assert_eq!((host.status, host.status_since), (HostStatus::Refused, 18.0));
        }
        check_all(&shared, id, 28.0, [OPEN]);
        assert_eq!(
            logged(&shared),
            [
                (4.0, EventKind::Refused),
                (10.0, EventKind::OutageChanged { refused: false }),
                (18.0, EventKind::OutageChanged { refused: true }),
                (28.0, EventKind::Up { outage_secs: 24.0 })
            ]
        );
        assert_eq!(
            *heard.lock().unwrap(),
            [EventKind::Refused, EventKind::Up { outage_secs: 24.0 }],
            "one alert when it closes, and one when it's open again"
        );
        let state = shared.read();
        assert_eq!(state.events[0].host_address, "10.0.0.1:443");
        assert_eq!(state.events[0].port, Some(443));
    }

    #[test]
    fn a_port_is_out_after_three_failures_alike_or_not() {
        let (shared, id) = shared_with_port();
        // A busy service can refuse one connection.
        check_all(&shared, id, 0.0, [OPEN, REFUSED, REFUSED, OPEN]);
        assert!(logged(&shared).is_empty());
        check_all(&shared, id, 8.0, [REFUSED, SILENT, SILENT]);
        assert_eq!(logged(&shared), [(8.0, EventKind::Down)]);
        // One refusal among checks without an answer doesn't change what's wrong.
        check_all(&shared, id, 14.0, [REFUSED, SILENT, REFUSED, REFUSED, SILENT]);
        assert_eq!(logged(&shared).len(), 1);
        assert_eq!(shared.read().hosts[0].status, HostStatus::Down);
    }

    #[test]
    fn a_host_that_refused_was_heard_from() {
        let (shared, id) = shared_with_port();
        let heard = listen(&shared);
        check_all(&shared, id, 0.0, [SILENT; 3]);
        assert!(shared.read().hosts[0].never_answered());
        check_all(&shared, id, 6.0, [REFUSED; 3]);
        assert_eq!(shared.read().hosts[0].status, HostStatus::Refused);
        check_all(&shared, id, 12.0, [SILENT; 3]);
        let state = shared.read();
        assert_eq!(state.hosts[0].status, HostStatus::Down);
        assert!(!state.hosts[0].never_answered(), "someone is there");
        drop(state);
        // The port was never open, so nothing here is an alert.
        check_all(&shared, id, 18.0, [OPEN]);
        assert!(heard.lock().unwrap().is_empty(), "{:?}", heard.lock().unwrap());
    }

    #[test]
    fn refused_connections_count_toward_the_loss_limit() {
        let (shared, id) = shared_with_port();
        shared.write().alerts.limits = Limits {
            pings: 5,
            loss_pct: Some(40.0),
            slow_ms: None,
        };
        check_all(&shared, id, 0.0, [OPEN, OPEN, REFUSED, SILENT, OPEN]);
        let loss = EventKind::Loss {
            lost: 2,
            pings: 5,
            limit_pct: 40.0,
        };
        assert_eq!(logged(&shared), [(8.0, loss)]);
    }

    #[test]
    fn ports_are_checked_less_often_and_silent_ones_share_their_turns() {
        let (monitor, _) = monitor_with(&["10.0.0.1"]);
        for spec in crate::parse_targets("10.0.0.0/24:443") {
            monitor.add_for_test(spec);
        }
        monitor.edit_for_test(|state| {
            for host in &mut state.hosts {
                host.addr = host.spec.host.parse().ok();
            }
            state.hosts[1].answered = true;
        });
        let secs = |index: usize| {
            let state = monitor.read();
            state.interval_of(&state.hosts[index]).as_secs_f64()
        };
        assert_eq!(secs(0), 1.0, "a ping keeps the interval");
        assert_eq!(secs(1), 2.0, "a port that answered is checked every 2 s");
        assert_eq!(secs(2), 253.0 * 0.05, "the rest share 20 tries a second");
        monitor.update_settings(|s| s.interval = Duration::from_secs(30));
        assert_eq!((secs(0), secs(1), secs(2)), (30.0, 30.0, 30.0));
    }

    #[test]
    fn silent_ports_still_count_as_down_when_their_turns_are_far_apart() {
        let (monitor, _) = monitor_with(&[]);
        for spec in crate::parse_targets("10.0.0.0/24:443, 10.0.1.0/24:443") {
            monitor.add_for_test(spec);
        }
        monitor.edit_for_test(|state| {
            for host in &mut state.hosts {
                host.addr = host.spec.host.parse().ok();
            }
        });
        let id = monitor.read().hosts[0].id;
        for turn in 0..3 {
            let seq = monitor.shared.begin_probe(id, f64::from(turn) * 25.4).unwrap();
            monitor.shared.finish_probe(id, seq, SILENT, 3);
        }
        assert!(monitor.read().hosts[0].never_answered());
    }

    #[tokio::test]
    async fn turns_of_silent_ports_keep_their_distance() {
        let shared = Arc::new(Shared::new(ProbeSettings::default()));
        let turns: Vec<_> = (0..20)
            .map(|_| {
                let shared = Arc::clone(&shared);
                tokio::spawn(async move { shared.take_port_turn().await })
            })
            .collect();
        for turn in turns {
            turn.await.unwrap();
        }
        let took = shared.started.elapsed();
        assert!(took >= SILENT_PORT_GAP * 20, "{took:?}");
    }

    #[test]
    fn a_ports_next_check_never_comes_early() {
        let started = Instant::now();
        let interval = PORT_INTERVAL_MIN;
        let least = interval - Duration::from_millis(1);
        for id in 1..=254 {
            let first = started + Duration::from_millis(50 * id);
            let second = next_turn(started, first, interval, least, HostId(id));
            let gap = second - first;
            assert!(gap >= least && gap <= interval * 2, "{gap:?}");
            let third = next_turn(started, second, interval, least, HostId(id));
            assert!((third - second).abs_diff(interval) < Duration::from_micros(1));
        }
    }

    /// A service on loopback stops and starts again, as a monitor sees it.
    #[test]
    fn a_port_opens_and_closes_with_its_service() {
        let monitor = Monitor::new(ProbeSettings {
            down_after: 1,
            network_lookups: false,
            ..ProbeSettings::default()
        });
        let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dest = service.local_addr().unwrap();
        let id = monitor.add(crate::parse_targets(&dest.to_string()).remove(0));
        let wait_for = |status: HostStatus| {
            for _ in 0..500 {
                if monitor.read().host(id).unwrap().status == status {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("the port isn't {status:?}");
        };
        wait_for(HostStatus::Up);
        drop(service);
        wait_for(HostStatus::Refused);
        let _service = std::net::TcpListener::bind(dest).unwrap();
        wait_for(HostStatus::Up);
        let kinds: Vec<_> = monitor.read().events.iter().map(|e| e.kind.clone()).collect();
        assert!(
            matches!(kinds[..], [EventKind::Refused, EventKind::Up { .. }]),
            "{kinds:?}"
        );
    }

    #[test]
    fn out_of_order_results_are_processed_in_send_order() {
        let (shared, id) = shared_with_host();
        let seqs: Vec<u64> = (1..=4).map(|t| shared.begin_probe(id, t as f64).unwrap()).collect();
        // The three timeouts finish after the later reply arrives.
        shared.finish_probe(id, seqs[3], reply(EchoStatus::Reply), 3);
        assert_eq!(shared.state.read().unwrap().hosts[0].status, HostStatus::Resolving);
        for &seq in &seqs[..3] {
            shared.finish_probe(id, seq, reply(EchoStatus::TimedOut), 3);
        }
        let state = shared.state.read().unwrap();
        let kinds: Vec<_> = state.events.iter().map(|e| e.kind.clone()).collect();
        assert_eq!(kinds, [EventKind::Down, EventKind::Up { outage_secs: 3.0 }]);
    }
}
