//! Which models stay loaded, and for how long: the server's side of the Loading rules.
//!
//! The shape follows Ollama's scheduler. Every loaded model has a `keep_alive` (Ollama's field and
//! values): each use sets its expiry to now plus that duration, a background task (the reaper)
//! unloads a model once its expiry passes and nothing is using it, and the default comes from the
//! `keep_alive` setting (`--keep-alive`, five minutes when unset). The dictation model (the saved
//! default speech model) is pinned: it never expires and is never evicted. Before a model loads,
//! its memory need is estimated (file size plus a context allowance) against free memory (the
//! graphics device's when it reports one, else RAM); when that is short, the least recently used
//! model that is not pinned is let go, and a load is refused only when pinned models alone leave
//! too little. Nothing is ever loaded ahead of a request or a load call.
//!
//! Loads go through [`Residency::begin_load`]: the first caller for a model leads the load, every
//! later one joins it and waits for its outcome, so a request for a model still loading waits for
//! it rather than failing. An unload during a load cancels it: the loaded model is dropped the
//! moment the load ends.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use crate::app::App;
use crate::errors::{internal, ApiError, ApiResult};

/// How long a model that is not pinned stays loaded after its last use, unless the setting or a
/// request says otherwise.
pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(5 * 60);

/// How often the reaper looks even when no expiry is due, to pick up models loaded by paths that
/// do not report to it (the startup load, setting a new default).
const IDLE_TICK: Duration = Duration::from_secs(30);

/// How long a model stays loaded after its last use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepAlive {
    /// Never unloaded for being idle.
    Forever,
    /// Unloaded this long after its last use; zero unloads it as soon as it is free.
    For(Duration),
}

impl KeepAlive {
    /// The stored form (`keep_alive` setting, `RuntimeLimits::keep_alive_ms`): milliseconds, any
    /// negative value meaning forever.
    pub fn from_ms(ms: i64) -> Self {
        if ms < 0 {
            KeepAlive::Forever
        } else {
            KeepAlive::For(Duration::from_millis(ms as u64))
        }
    }

    pub fn as_ms(self) -> i64 {
        match self {
            KeepAlive::Forever => -1,
            KeepAlive::For(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        }
    }

    pub fn unloads_now(self) -> bool {
        self == KeepAlive::For(Duration::ZERO)
    }

    /// Reads a JSON `keep_alive` the way Ollama does: a number is seconds, a string is a number of
    /// seconds or a duration (`"5m"`, `"1h30m"`, `"300ms"`), anything negative is forever, and
    /// `"forever"` is accepted too. `null` or absent is `None` (use the default).
    pub fn parse(value: &Value) -> Result<Option<Self>, String> {
        match value {
            Value::Null => Ok(None),
            Value::Number(number) => number
                .as_f64()
                .map(Self::from_seconds)
                .map(Some)
                .ok_or_else(|| "keep_alive is not a usable number".to_owned()),
            Value::String(text) => Self::parse_text(text).map(Some),
            _ => Err(
                "keep_alive must be a duration string such as \"5m\" or a number of seconds"
                    .to_owned(),
            ),
        }
    }

    /// Reads a `keep_alive` given as text (a multipart field, a CLI flag).
    pub fn parse_text(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("forever") || text.eq_ignore_ascii_case("infinite") {
            return Ok(KeepAlive::Forever);
        }
        if let Ok(seconds) = text.parse::<f64>() {
            if seconds.is_finite() {
                return Ok(Self::from_seconds(seconds));
            }
        }
        let (negative, duration) = parse_go_duration(text).ok_or_else(|| {
            format!(
                "keep_alive '{text}' is not a duration: use \"forever\", \"-1\", \"0\", a number \
                 of seconds or a duration such as \"5m\" or \"1h30m\""
            )
        })?;
        Ok(if negative && !duration.is_zero() {
            KeepAlive::Forever
        } else {
            KeepAlive::For(duration)
        })
    }

    fn from_seconds(seconds: f64) -> Self {
        if seconds < 0.0 {
            KeepAlive::Forever
        } else {
            KeepAlive::For(Duration::from_secs_f64(seconds.min(1e12)))
        }
    }

    /// Shown in API answers: `"forever"` or whole seconds as Ollama prints them (`"5m0s"` style is
    /// not needed; seconds are unambiguous).
    pub fn to_json(self) -> Value {
        match self {
            KeepAlive::Forever => json!("forever"),
            KeepAlive::For(duration) => json!(format!("{}s", duration.as_secs())),
        }
    }
}

/// Go's `time.ParseDuration` grammar, which Ollama uses: an optional sign, then one or more
/// decimal numbers each followed by a unit (`ns`, `us`, `µs`, `ms`, `s`, `m`, `h`).
fn parse_go_duration(text: &str) -> Option<(bool, Duration)> {
    let (negative, mut rest) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if rest.is_empty() {
        return None;
    }
    let mut total = 0f64;
    while !rest.is_empty() {
        let number_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if number_end == 0 {
            return None;
        }
        let number: f64 = rest[..number_end].parse().ok()?;
        rest = &rest[number_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let seconds_per_unit = match &rest[..unit_end] {
            "ns" => 1e-9,
            "us" | "µs" | "μs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        rest = &rest[unit_end..];
        total += number * seconds_per_unit;
    }
    Some((negative, Duration::from_secs_f64(total.min(1e12))))
}

/// The roles a model can be loaded for; one model per role at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Speech,
    Language,
    /// Text embeddings: never pinned, loaded beside the inference queue like a language model.
    Embeddings,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Speech => "speech",
            Role::Language => "llm",
            Role::Embeddings => "embedding",
        }
    }
}

/// A rough memory need: the weights (the file) plus room for the context. A language model gets
/// half its file size again (its key-value cache for the 8192-token window the chat route uses,
/// at least 512 MiB), a speech model a quarter (encoder activations, at least 128 MiB), an
/// embedding model half again (activations for a window of 16 inputs, at least 128 MiB).
pub fn estimate_bytes(role: Role, file_bytes: u64) -> u64 {
    const MIB: u64 = 1024 * 1024;
    let extra = match role {
        Role::Language => (file_bytes / 2).max(512 * MIB),
        Role::Speech => (file_bytes / 4).max(128 * MIB),
        Role::Embeddings => (file_bytes / 2).max(128 * MIB),
    };
    file_bytes.saturating_add(extra)
}

/// A loaded model as the eviction choice sees it.
#[derive(Debug, Clone)]
pub struct Resident {
    pub id: String,
    pub role: Role,
    pub bytes: u64,
    pub last_used: Instant,
    pub pinned: bool,
    pub in_use: bool,
}

/// Which loaded models to let go so a model of `role` needing `need` bytes fits in `free` bytes.
/// The model already loaded for the same role is replaced anyway, so its memory counts as free.
/// The others go least recently used first; pinned models and models a request is using stay.
/// `free: None` (unknown) never evicts and never refuses. `Err` is the reason the load is refused.
pub fn plan_room(
    residents: &[Resident],
    role: Role,
    need: u64,
    free: Option<u64>,
) -> Result<Vec<String>, String> {
    let Some(free) = free else {
        return Ok(Vec::new());
    };
    let mut available = free.saturating_add(
        residents
            .iter()
            .filter(|resident| resident.role == role)
            .map(|resident| resident.bytes)
            .sum(),
    );
    if need <= available {
        return Ok(Vec::new());
    }
    let mut candidates: Vec<&Resident> = residents
        .iter()
        .filter(|resident| resident.role != role && !resident.pinned && !resident.in_use)
        .collect();
    candidates.sort_by_key(|resident| resident.last_used);
    let mut evict = Vec::new();
    for candidate in candidates {
        evict.push(candidate.id.clone());
        available = available.saturating_add(candidate.bytes);
        if need <= available {
            return Ok(evict);
        }
    }
    let kept: Vec<&str> = residents
        .iter()
        .filter(|resident| resident.role != role && (resident.pinned || resident.in_use))
        .map(|resident| resident.id.as_str())
        .collect();
    let mib = |bytes: u64| bytes / (1024 * 1024);
    Err(if kept.is_empty() {
        format!(
            "the model needs about {} MiB and only {} MiB of memory is free",
            mib(need),
            mib(available)
        )
    } else {
        format!(
            "the model needs about {} MiB and only {} MiB is free with the models that must stay \
             loaded ({}) still loaded",
            mib(need),
            mib(available),
            kept.join(", ")
        )
    })
}

struct Entry {
    role: Role,
    last_used: Instant,
    /// `None`: forever.
    expires_at: Option<Instant>,
    keep_alive: KeepAlive,
    bytes: u64,
    in_use: usize,
    /// The reaper chose it and is waiting for the inference slot to unload it; a use clears this.
    unloading: bool,
}

/// How a load ended, as the callers that joined it see it.
pub type LoadOutcome = Option<Result<(), String>>;

/// What [`Residency::begin_load`] hands a caller.
pub enum Join {
    /// Nobody is loading this model: this caller loads it and reports with [`LoadTicket::finish`].
    Leader(LoadTicket),
    /// Another caller is loading it: wait for that with [`wait_for_load`].
    Follower(watch::Receiver<LoadOutcome>),
}

struct Inflight {
    role: Role,
    outcome: watch::Sender<LoadOutcome>,
    cancelled: Arc<AtomicBool>,
}

type InflightMap = Arc<Mutex<HashMap<String, Inflight>>>;

/// The leader's side of a load. Dropping it without [`finish`](Self::finish) reports the load as
/// abandoned, so the callers waiting on it never hang.
pub struct LoadTicket {
    id: String,
    inflight: InflightMap,
    cancelled: Arc<AtomicBool>,
    finished: bool,
}

/// The error text a load cancelled by an unload ends with.
pub const CANCELLED: &str = "the model was unloaded while it was loading";

impl LoadTicket {
    /// True once an unload asked for this load to be dropped.
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn finish(mut self, outcome: Result<(), String>) {
        self.report(outcome);
    }

    fn report(&mut self, outcome: Result<(), String>) {
        self.finished = true;
        if let Ok(mut inflight) = self.inflight.lock() {
            if let Some(entry) = inflight.remove(&self.id) {
                let _ = entry.outcome.send(Some(outcome));
            }
        }
    }
}

impl Drop for LoadTicket {
    fn drop(&mut self) {
        if !self.finished {
            self.report(Err("the load was abandoned".to_owned()));
        }
    }
}

/// Waits for a load another caller leads.
pub async fn wait_for_load(mut outcome: watch::Receiver<LoadOutcome>) -> Result<(), String> {
    loop {
        if let Some(result) = outcome.borrow_and_update().clone() {
            return result;
        }
        if outcome.changed().await.is_err() {
            return outcome
                .borrow()
                .clone()
                .unwrap_or_else(|| Err("the load was abandoned".to_owned()));
        }
    }
}

/// Loaded-model bookkeeping: expiries, last use, loads in flight. Lives in `App::residency`.
pub struct Residency {
    entries: Mutex<HashMap<String, Entry>>,
    inflight: InflightMap,
    /// Wakes the reaper when an expiry may have moved earlier.
    wake: Arc<Notify>,
}

impl Default for Residency {
    fn default() -> Self {
        Self::new()
    }
}

impl Residency {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            wake: Arc::new(Notify::new()),
        }
    }

    /// Records a use of a loaded model: its last use is now and it expires `keep_alive` from now.
    pub fn touch(&self, id: &str, role: Role, keep_alive: KeepAlive, bytes: u64) {
        let now = Instant::now();
        if let Ok(mut entries) = self.entries.lock() {
            let entry = entries.entry(id.to_owned()).or_insert(Entry {
                role,
                last_used: now,
                expires_at: None,
                keep_alive,
                bytes,
                in_use: 0,
                unloading: false,
            });
            entry.role = role;
            entry.last_used = now;
            entry.keep_alive = keep_alive;
            entry.expires_at = expiry(now, keep_alive);
            entry.unloading = false;
            if bytes > 0 {
                entry.bytes = bytes;
            }
        }
        self.wake.notify_one();
    }

    /// Records a model loaded by a path that did not report it, with the default keep-alive.
    fn adopt(&self, id: &str, role: Role, keep_alive: KeepAlive, bytes: u64) {
        let known = self
            .entries
            .lock()
            .map(|entries| entries.contains_key(id))
            .unwrap_or(true);
        if !known {
            self.touch(id, role, keep_alive, bytes);
        }
    }

    /// The keep-alive the model has now, if it is tracked.
    pub fn keep_alive_of(&self, id: &str) -> Option<KeepAlive> {
        let entries = self.entries.lock().ok()?;
        entries.get(id).map(|entry| entry.keep_alive)
    }

    pub fn forget(&self, id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(id);
        }
    }

    fn begin_use(&self, id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(id) {
                entry.in_use += 1;
                entry.unloading = false;
            }
        }
    }

    fn end_use(&self, id: &str, role: Role, keep_alive: KeepAlive) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(id) {
                entry.in_use = entry.in_use.saturating_sub(1);
            }
        }
        self.touch(id, role, keep_alive, 0);
    }

    /// Models whose expiry has passed, that nothing is using and that are not pinned.
    fn due(&self, now: Instant, pinned: Option<&str>) -> Vec<(String, Role)> {
        let Ok(entries) = self.entries.lock() else {
            return Vec::new();
        };
        entries
            .iter()
            .filter(|(id, entry)| {
                Some(id.as_str()) != pinned
                    && entry.in_use == 0
                    && !entry.unloading
                    && entry.expires_at.is_some_and(|at| at <= now)
            })
            .map(|(id, entry)| (id.clone(), entry.role))
            .collect()
    }

    fn mark_unloading(&self, id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(id) {
                entry.unloading = true;
            }
        }
    }

    /// Still chosen for unloading: nothing used it since the reaper picked it.
    fn still_unloading(&self, id: &str) -> bool {
        self.entries
            .lock()
            .map(|entries| {
                entries
                    .get(id)
                    .is_some_and(|entry| entry.unloading && entry.in_use == 0)
            })
            .unwrap_or(false)
    }

    fn next_deadline(&self, pinned: Option<&str>) -> Option<Instant> {
        let entries = self.entries.lock().ok()?;
        entries
            .iter()
            .filter(|(id, entry)| Some(id.as_str()) != pinned && !entry.unloading)
            .filter_map(|(_, entry)| entry.expires_at)
            .min()
    }

    fn residents(&self, pinned: Option<&str>) -> Vec<Resident> {
        let Ok(entries) = self.entries.lock() else {
            return Vec::new();
        };
        entries
            .iter()
            .map(|(id, entry)| Resident {
                id: id.clone(),
                role: entry.role,
                bytes: entry.bytes,
                last_used: entry.last_used,
                pinned: Some(id.as_str()) == pinned,
                in_use: entry.in_use > 0,
            })
            .collect()
    }

    /// Joins the load of `id` already running, or makes this caller its leader.
    pub fn begin_load(&self, id: &str, role: Role) -> Join {
        let mut inflight = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = inflight.get(id) {
            return Join::Follower(entry.outcome.subscribe());
        }
        let (outcome, _) = watch::channel(None);
        let cancelled = Arc::new(AtomicBool::new(false));
        inflight.insert(
            id.to_owned(),
            Inflight {
                role,
                outcome,
                cancelled: cancelled.clone(),
            },
        );
        Join::Leader(LoadTicket {
            id: id.to_owned(),
            inflight: self.inflight.clone(),
            cancelled,
            finished: false,
        })
    }

    /// Asks a load of `id` in flight to drop its model when it ends. True if one was in flight.
    pub fn cancel_load(&self, id: &str) -> bool {
        let inflight = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        match inflight.get(id) {
            Some(entry) => {
                entry.cancelled.store(true, Ordering::Release);
                true
            }
            None => false,
        }
    }

    pub fn loading_role(&self, id: &str) -> Option<Role> {
        let inflight = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        inflight.get(id).map(|entry| entry.role)
    }

    fn loading(&self) -> Vec<(String, Role)> {
        let inflight = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        inflight
            .iter()
            .map(|(id, entry)| (id.clone(), entry.role))
            .collect()
    }

    /// What the state endpoints show for a loaded model: when it expires and how long it is kept.
    fn view(&self, id: &str, now: Instant, pinned: bool) -> Value {
        let entries = self.entries.lock().ok();
        let entry = entries.as_ref().and_then(|entries| entries.get(id));
        let expires_at = if pinned {
            None
        } else {
            entry.and_then(|entry| entry.expires_at)
        };
        json!({
            "pinned": pinned,
            "keep_alive": if pinned { KeepAlive::Forever.to_json() } else {
                entry.map(|entry| entry.keep_alive.to_json()).unwrap_or(Value::Null)
            },
            "expires_at": expires_at.map(|at| rfc3339(wall_clock(at, now))),
            "size_bytes": entry.map(|entry| entry.bytes),
            "in_use": entry.is_some_and(|entry| entry.in_use > 0),
        })
    }
}

fn expiry(now: Instant, keep_alive: KeepAlive) -> Option<Instant> {
    match keep_alive {
        KeepAlive::Forever => None,
        KeepAlive::For(duration) => Some(
            now.checked_add(duration)
                .unwrap_or(now + Duration::from_secs(1_000_000_000)),
        ),
    }
}

fn wall_clock(at: Instant, now: Instant) -> SystemTime {
    let wall_now = SystemTime::now();
    if at >= now {
        wall_now + (at - now)
    } else {
        wall_now - (now - at)
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` (UTC), the RFC 3339 form Ollama's `expires_at` uses.
pub fn rfc3339(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

// ---- The parts that read the App ----

/// The keep-alive a use gets when its request names none: the setting, else five minutes.
pub fn default_keep_alive(app: &App) -> KeepAlive {
    app.limits
        .read()
        .ok()
        .and_then(|limits| limits.keep_alive_ms)
        .map(KeepAlive::from_ms)
        .unwrap_or(KeepAlive::For(DEFAULT_KEEP_ALIVE))
}

/// The pinned model: the saved default speech model (the dictation model).
pub fn pinned_id(app: &App) -> Option<String> {
    crate::store::selected_id(app).ok().flatten()
}

fn file_bytes(app: &App, id: &str) -> u64 {
    crate::store::installed_file(app, id)
        .ok()
        .flatten()
        .and_then(|file| {
            file.size_bytes
                .or_else(|| std::fs::metadata(&file.path).ok().map(|meta| meta.len()))
        })
        .unwrap_or(0)
}

/// The estimated memory a model of `role` with id `id` needs, from its installed file.
pub fn estimated_need(app: &App, id: &str, role: Role) -> u64 {
    estimate_bytes(role, file_bytes(app, id))
}

/// The ids loaded in each slot now: speech, language, embeddings.
fn loaded_ids(app: &App) -> (Option<String>, Option<String>, Option<String>) {
    let speech = app
        .loaded
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|loaded| loaded.id.clone()));
    let language = app
        .language
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|loaded| loaded.id.clone()));
    let embedding = app
        .embedding
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|loaded| loaded.id.clone()));
    (speech, language, embedding)
}

/// Brings the bookkeeping in line with the slots: a loaded model nobody reported gets an entry
/// with the default keep-alive, an entry whose model is no longer loaded goes.
pub fn reconcile(app: &App) {
    let (speech, language, embedding) = loaded_ids(app);
    let keep_alive = default_keep_alive(app);
    for (id, role) in [
        (speech.as_ref(), Role::Speech),
        (language.as_ref(), Role::Language),
        (embedding.as_ref(), Role::Embeddings),
    ] {
        if let Some(id) = id {
            app.residency
                .adopt(id, role, keep_alive, estimated_need(app, id, role));
        }
    }
    if let Ok(mut entries) = app.residency.entries.lock() {
        entries.retain(|id, _| {
            Some(id) == speech.as_ref()
                || Some(id) == language.as_ref()
                || Some(id) == embedding.as_ref()
        });
    }
}

/// The keep-alive a use sets: the request's own, else the one the model already has (a load call
/// or an earlier request chose it), else the default.
fn resolve(app: &App, id: &str, keep_alive: Option<KeepAlive>) -> KeepAlive {
    keep_alive
        .or_else(|| app.residency.keep_alive_of(id))
        .unwrap_or_else(|| default_keep_alive(app))
}

/// Records a use of `id` with the keep-alive [`resolve`] picks.
pub fn touch(app: &App, id: &str, role: Role, keep_alive: Option<KeepAlive>) {
    let keep_alive = resolve(app, id, keep_alive);
    let bytes = estimated_need(app, id, role);
    app.residency.touch(id, role, keep_alive, bytes);
}

/// Held for the whole of a request that runs on a model: the reaper leaves the model alone
/// meanwhile, and the request's keep-alive counts from when it ends.
pub struct UseGuard {
    app: Arc<App>,
    id: String,
    role: Role,
    keep_alive: KeepAlive,
}

impl UseGuard {
    pub fn new(app: &Arc<App>, id: &str, role: Role, keep_alive: Option<KeepAlive>) -> Self {
        let keep_alive = resolve(app, id, keep_alive);
        touch(app, id, role, Some(keep_alive));
        app.residency.begin_use(id);
        Self {
            app: app.clone(),
            id: id.to_owned(),
            role,
            keep_alive,
        }
    }
}

impl Drop for UseGuard {
    fn drop(&mut self) {
        self.app
            .residency
            .end_use(&self.id, self.role, self.keep_alive);
    }
}

/// Free memory for a model: the graphics device's when one reports it and the backend may use
/// it, else the RAM available. `None` when neither can be read.
pub fn free_memory(app: &App) -> Option<u64> {
    let cpu_only = crate::store::backend_preference(app)
        .map(|preference| preference == "cpu")
        .unwrap_or(false);
    if !cpu_only {
        let gpu = transcribe_cpp::devices()
            .into_iter()
            .filter(|device| device.kind != "cpu" && device.memory_free > 0)
            .map(|device| device.memory_free)
            .max();
        if gpu.is_some() {
            return gpu;
        }
    }
    crate::sysinfo::available_memory_bytes()
}

/// Lets go of the least recently used models that are not pinned until a model of `role` with id
/// `id` fits, or refuses (409 `insufficient_memory`) when pinned models alone leave too little.
pub fn make_room(app: &App, id: &str, role: Role) -> ApiResult<()> {
    reconcile(app);
    let need = estimated_need(app, id, role);
    let pinned = pinned_id(app);
    let residents: Vec<Resident> = app
        .residency
        .residents(pinned.as_deref())
        .into_iter()
        .filter(|resident| resident.id != id)
        .collect();
    let free = free_memory(app);
    let evict = plan_room(&residents, role, need, free).map_err(|reason| {
        ApiError::new(StatusCode::CONFLICT, "insufficient_memory", reason).with_details(json!({
            "model": id,
            "needed_bytes": need,
            "free_bytes": free,
            "pinned": pinned,
        }))
    })?;
    for victim in evict {
        let role = residents
            .iter()
            .find(|resident| resident.id == victim)
            .map(|resident| resident.role);
        let _ = match role {
            Some(Role::Language) => drop_language(app, &victim)?,
            Some(Role::Embeddings) => drop_embedding(app, &victim)?,
            // A transcription still running keeps its own handle; the memory goes when it ends.
            Some(Role::Speech) => drop_speech(app, &victim)?,
            None => false,
        };
        eprintln!("unloaded {victim} to make room for {id}");
    }
    Ok(())
}

/// Clears the language slot if it holds `id`. A request still running keeps its own handle.
pub fn drop_language(app: &App, id: &str) -> ApiResult<bool> {
    let mut slot = app.language.lock().map_err(internal)?;
    let matched = slot.as_ref().is_some_and(|loaded| loaded.id == id);
    if matched {
        *slot = None;
    }
    drop(slot);
    app.residency.forget(id);
    Ok(matched)
}

/// Clears the embedding slot if it holds `id`. A request still running keeps its own handle.
pub fn drop_embedding(app: &App, id: &str) -> ApiResult<bool> {
    let mut slot = app.embedding.lock().map_err(internal)?;
    let matched = slot.as_ref().is_some_and(|loaded| loaded.id == id);
    if matched {
        *slot = None;
    }
    drop(slot);
    app.residency.forget(id);
    Ok(matched)
}

/// Clears the speech slot if it holds `id`.
pub fn drop_speech(app: &App, id: &str) -> ApiResult<bool> {
    let mut slot = app.loaded.lock().map_err(internal)?;
    let matched = slot.as_ref().is_some_and(|loaded| loaded.id == id);
    if matched {
        *slot = None;
    }
    drop(slot);
    app.residency.forget(id);
    Ok(matched)
}

/// The loaded and loading models with their role and expiry, for `GET /models/manage/loaded` and
/// the registry's states. Keyed by model id.
pub fn snapshot(app: &App) -> HashMap<String, Value> {
    reconcile(app);
    let pinned = pinned_id(app);
    let now = Instant::now();
    let (speech, language, embedding) = loaded_ids(app);
    let mut out = HashMap::new();
    for (id, role) in [
        (speech, Role::Speech),
        (language, Role::Language),
        (embedding, Role::Embeddings),
    ] {
        if let Some(id) = id {
            let is_pinned = pinned.as_deref() == Some(id.as_str());
            let mut view = app.residency.view(&id, now, is_pinned);
            view["model"] = json!(id);
            view["kind"] = json!(role.as_str());
            view["state"] = json!("loaded");
            view["loaded"] = json!(true);
            out.insert(id, view);
        }
    }
    let startup = app
        .loading
        .lock()
        .ok()
        .and_then(|status| status.as_ref().map(|status| status.model_id.clone()));
    let loading = app
        .residency
        .loading()
        .into_iter()
        .chain(startup.map(|id| (id, Role::Speech)));
    for (id, role) in loading {
        out.entry(id.clone()).or_insert_with(|| {
            json!({
                "model": id,
                "kind": role.as_str(),
                "state": "loading",
                "loaded": false,
                "pinned": pinned.as_deref() == Some(id.as_str()),
                "keep_alive": Value::Null,
                "expires_at": Value::Null,
                "size_bytes": estimated_need(app, &id, role),
                "in_use": false,
            })
        });
    }
    out
}

/// One pass of the reaper: unloads every model whose keep-alive ran out.
pub async fn reap(app: &Arc<App>) {
    reconcile(app);
    let pinned = pinned_id(app);
    for (id, role) in app.residency.due(Instant::now(), pinned.as_deref()) {
        app.residency.mark_unloading(&id);
        match role {
            Role::Language => {
                if app.residency.still_unloading(&id) {
                    let _ = drop_language(app, &id);
                    eprintln!("unloaded {id}: idle past its keep_alive");
                }
            }
            Role::Embeddings => {
                if app.residency.still_unloading(&id) {
                    let _ = drop_embedding(app, &id);
                    eprintln!("unloaded {id}: idle past its keep_alive");
                }
            }
            Role::Speech => {
                // The speech engine is shared with transcription: wait for the inference slot so
                // nothing runs on it, without holding up the reaper.
                let app = app.clone();
                tokio::spawn(async move {
                    let Ok(_permit) = app.inference.acquire_unbounded().await else {
                        return;
                    };
                    if app.residency.still_unloading(&id) && drop_speech(&app, &id).unwrap_or(false)
                    {
                        eprintln!("unloaded {id}: idle past its keep_alive");
                        restore_pinned(&app);
                    }
                });
            }
        }
    }
}

/// After a speech model that is not the dictation model was let go, the dictation model goes back
/// in the speech slot: it is pinned, so it is always loaded.
fn restore_pinned(app: &App) {
    let Some(id) = pinned_id(app) else {
        return;
    };
    let empty = app
        .loaded
        .lock()
        .map(|slot| slot.is_none())
        .unwrap_or(false);
    let busy = app
        .loading
        .lock()
        .map(|slot| slot.is_some())
        .unwrap_or(true);
    if !empty || busy {
        return;
    }
    let Ok(file) = crate::api::require_installed_verified(app, &id) else {
        return;
    };
    let Ok(preference) = crate::store::backend_preference(app) else {
        return;
    };
    let live_caps = app.live_caps.clone();
    crate::engine::spawn_tracked_load(
        app.loading.clone(),
        app.loaded.clone(),
        id.clone(),
        move || {
            crate::engine::load_engine(&file.path, &preference).map(|(model, diagnostic)| {
                if let Ok(mut caps) = live_caps.lock() {
                    caps.insert(id.clone(), crate::engine::caps_for(&model));
                }
                crate::engine::LoadedModel::new(id, model, diagnostic)
            })
        },
    );
}

/// Starts the reaper. It holds the app only weakly, so it ends when the app is dropped.
pub fn spawn_reaper(app: &Arc<App>) -> tokio::task::JoinHandle<()> {
    let weak: Weak<App> = Arc::downgrade(app);
    tokio::spawn(async move {
        loop {
            let (deadline, wake) = {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                reap(&app).await;
                let pinned = pinned_id(&app);
                let idle = Instant::now() + IDLE_TICK;
                let deadline = app
                    .residency
                    .next_deadline(pinned.as_deref())
                    .map_or(idle, |at| at.min(idle));
                (deadline, app.residency.wake.clone())
            };
            // A touch since the last pass left a permit in `wake`, so it is never missed.
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                _ = wake.notified() => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_alive_parses_like_ollama() {
        let parse = |value: Value| KeepAlive::parse(&value).unwrap();
        assert_eq!(parse(Value::Null), None);
        assert_eq!(parse(json!(-1)), Some(KeepAlive::Forever));
        assert_eq!(parse(json!("-1")), Some(KeepAlive::Forever));
        assert_eq!(parse(json!("-1m")), Some(KeepAlive::Forever));
        assert_eq!(parse(json!("forever")), Some(KeepAlive::Forever));
        assert_eq!(parse(json!(0)), Some(KeepAlive::For(Duration::ZERO)));
        assert_eq!(parse(json!("0")), Some(KeepAlive::For(Duration::ZERO)));
        assert_eq!(parse(json!("0s")), Some(KeepAlive::For(Duration::ZERO)));
        assert_eq!(
            parse(json!(300)),
            Some(KeepAlive::For(Duration::from_secs(300)))
        );
        assert_eq!(
            parse(json!("300")),
            Some(KeepAlive::For(Duration::from_secs(300)))
        );
        assert_eq!(
            parse(json!(1.5)),
            Some(KeepAlive::For(Duration::from_millis(1500)))
        );
        assert_eq!(
            parse(json!("5m")),
            Some(KeepAlive::For(Duration::from_secs(300)))
        );
        assert_eq!(
            parse(json!("30m")),
            Some(KeepAlive::For(Duration::from_secs(1800)))
        );
        assert_eq!(
            parse(json!("1h30m")),
            Some(KeepAlive::For(Duration::from_secs(5400)))
        );
        assert_eq!(
            parse(json!("1.5h")),
            Some(KeepAlive::For(Duration::from_secs(5400)))
        );
        assert_eq!(
            parse(json!("250ms")),
            Some(KeepAlive::For(Duration::from_millis(250)))
        );
        assert!(parse(json!(0)).unwrap().unloads_now());
        for bad in [
            json!("soon"),
            json!("5x"),
            json!("m"),
            json!(""),
            json!(true),
            json!([1]),
        ] {
            assert!(KeepAlive::parse(&bad).is_err(), "{bad} was accepted");
        }
        assert_eq!(
            KeepAlive::from_ms(KeepAlive::Forever.as_ms()),
            KeepAlive::Forever
        );
        assert_eq!(KeepAlive::For(Duration::from_secs(5)).as_ms(), 5000);
    }

    #[test]
    fn rfc3339_formats_utc() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_765_710_245)),
            "2025-12-14T11:04:05Z"
        );
    }

    fn resident(id: &str, role: Role, mib: u64, age_s: u64, pinned: bool) -> Resident {
        Resident {
            id: id.to_owned(),
            role,
            bytes: mib * 1024 * 1024,
            last_used: Instant::now() + Duration::from_secs(10_000 - age_s),
            pinned,
            in_use: false,
        }
    }

    const MIB: u64 = 1024 * 1024;

    #[tokio::test(start_paused = true)]
    async fn eviction_lets_go_of_the_least_recently_used_first() {
        // Several roles are only two today; the choice itself is general.
        let residents = vec![
            resident("old", Role::Speech, 1000, 600, false),
            resident("newer", Role::Speech, 1000, 10, false),
        ];
        let evict = plan_room(&residents, Role::Language, 1500 * MIB, Some(800 * MIB)).unwrap();
        assert_eq!(evict, vec!["old".to_owned()]);
        let evict = plan_room(&residents, Role::Language, 2500 * MIB, Some(800 * MIB)).unwrap();
        assert_eq!(evict, vec!["old".to_owned(), "newer".to_owned()]);
        // Enough free: nothing goes.
        assert!(
            plan_room(&residents, Role::Language, 500 * MIB, Some(800 * MIB))
                .unwrap()
                .is_empty()
        );
        // Unknown free memory: nothing goes, nothing is refused.
        assert!(plan_room(&residents, Role::Language, u64::MAX, None)
            .unwrap()
            .is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_pinned_model_is_never_evicted_and_a_load_it_crowds_out_is_refused() {
        let residents = vec![resident("dictation", Role::Speech, 1000, 3600, true)];
        let refused = plan_room(&residents, Role::Language, 3000 * MIB, Some(1000 * MIB));
        let reason = refused.unwrap_err();
        assert!(reason.contains("dictation"), "{reason}");
        assert!(reason.contains("3000 MiB"), "{reason}");
        // The model of the same role is replaced, so its memory counts as free.
        let language = vec![
            resident("dictation", Role::Speech, 1000, 3600, true),
            resident("old-llm", Role::Language, 2500, 1, false),
        ];
        assert!(
            plan_room(&language, Role::Language, 3000 * MIB, Some(1000 * MIB))
                .unwrap()
                .is_empty()
        );
        // A model a request is using stays too.
        let mut busy = resident("busy", Role::Language, 2000, 900, false);
        busy.in_use = true;
        assert!(plan_room(&[busy], Role::Speech, 2000 * MIB, Some(100 * MIB)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_model_expires_after_its_keep_alive_and_a_use_resets_it() {
        let residency = Residency::new();
        residency.touch("llm", Role::Language, KeepAlive::For(DEFAULT_KEEP_ALIVE), 1);
        residency.touch("dictation", Role::Speech, KeepAlive::For(Duration::ZERO), 1);
        let pinned = Some("dictation");
        assert!(residency.due(Instant::now(), pinned).is_empty());
        tokio::time::advance(Duration::from_secs(4 * 60)).await;
        assert!(residency.due(Instant::now(), pinned).is_empty());
        // Used again: the five minutes start over.
        residency.touch("llm", Role::Language, KeepAlive::For(DEFAULT_KEEP_ALIVE), 1);
        tokio::time::advance(Duration::from_secs(4 * 60)).await;
        assert!(residency.due(Instant::now(), pinned).is_empty());
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(
            residency.due(Instant::now(), pinned),
            vec![("llm".to_owned(), Role::Language)]
        );
        // Pinned: never due, whatever its keep-alive says.
        tokio::time::advance(Duration::from_secs(24 * 3600)).await;
        assert!(residency
            .due(Instant::now(), pinned)
            .iter()
            .all(|(id, _)| id != "dictation"));
        // A model in use is never due; forever never expires.
        residency.begin_use("llm");
        assert!(residency.due(Instant::now(), pinned).is_empty());
        residency.end_use("llm", Role::Language, KeepAlive::Forever);
        tokio::time::advance(Duration::from_secs(24 * 3600)).await;
        assert!(residency.due(Instant::now(), pinned).is_empty());
        assert_eq!(residency.next_deadline(pinned), None);
        // keep_alive 0: due as soon as the request ends.
        residency.touch("llm", Role::Language, KeepAlive::For(Duration::ZERO), 1);
        assert_eq!(residency.due(Instant::now(), pinned).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_for_a_model_still_loading_waits_for_that_load() {
        let residency = Arc::new(Residency::new());
        let Join::Leader(ticket) = residency.begin_load("llm", Role::Language) else {
            panic!("the first caller leads");
        };
        // The leader loads in the background; the call that started it is already back.
        let loader = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            ticket.finish(Ok(()));
        });
        assert_eq!(residency.loading_role("llm"), Some(Role::Language));
        let Join::Follower(outcome) = residency.begin_load("llm", Role::Language) else {
            panic!("a second caller joins");
        };
        let waiter = tokio::spawn(wait_for_load(outcome));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(!waiter.is_finished());
        loader.await.unwrap();
        assert_eq!(waiter.await.unwrap(), Ok(()));
        assert_eq!(residency.loading_role("llm"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_embedding_model_is_evicted_by_age_like_any_model_that_is_not_pinned() {
        let residents = vec![
            resident("dictation", Role::Speech, 1000, 3600, true),
            resident("embedder", Role::Embeddings, 300, 900, false),
            resident("llm", Role::Language, 2000, 60, false),
        ];
        // A speech load: the embedding model, least recently used, goes first.
        let evict = plan_room(&residents, Role::Speech, 2200 * MIB, Some(1000 * MIB)).unwrap();
        assert_eq!(evict, vec!["embedder".to_owned()]);
        // More needed: the language model goes next; the pinned dictation model never.
        let evict = plan_room(&residents, Role::Embeddings, 2500 * MIB, Some(400 * MIB)).unwrap();
        assert_eq!(evict, vec!["llm".to_owned()]);
        let evict = plan_room(&residents, Role::Language, 2600 * MIB, Some(400 * MIB)).unwrap();
        assert_eq!(evict, vec!["embedder".to_owned()]);
        // Younger than the language model: the language model goes first.
        let younger = vec![
            resident("embedder", Role::Embeddings, 300, 5, false),
            resident("llm", Role::Language, 2000, 60, false),
        ];
        let evict = plan_room(&younger, Role::Speech, 2100 * MIB, Some(100 * MIB)).unwrap();
        assert_eq!(evict, vec!["llm".to_owned()]);
        assert!(plan_room(&residents, Role::Language, 99_999 * MIB, Some(0))
            .unwrap_err()
            .contains("dictation"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_embedding_model_unloads_after_its_keep_alive_and_is_never_pinned() {
        let residency = Residency::new();
        residency.touch(
            "embedder",
            Role::Embeddings,
            KeepAlive::For(Duration::from_secs(60)),
            1,
        );
        // The pinned id is the dictation model's; an embedding model never is.
        let pinned = Some("dictation");
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(residency.due(Instant::now(), pinned).is_empty());
        residency.begin_use("embedder");
        tokio::time::advance(Duration::from_secs(120)).await;
        assert!(residency.due(Instant::now(), pinned).is_empty(), "in use");
        residency.end_use(
            "embedder",
            Role::Embeddings,
            KeepAlive::For(Duration::from_secs(60)),
        );
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(
            residency.due(Instant::now(), pinned),
            vec![("embedder".to_owned(), Role::Embeddings)]
        );
        let residents = residency.residents(pinned);
        assert!(residents.iter().all(|resident| !resident.pinned));
        assert_eq!(Role::Embeddings.as_str(), "embedding");
        assert!(estimate_bytes(Role::Embeddings, 146 * MIB) > 146 * MIB);
    }

    #[tokio::test]
    async fn an_unload_cancels_a_load_and_an_abandoned_load_never_hangs_its_waiters() {
        let residency = Residency::new();
        let Join::Leader(ticket) = residency.begin_load("llm", Role::Language) else {
            panic!("leader");
        };
        assert!(residency.cancel_load("llm"));
        assert!(ticket.cancelled());
        let Join::Follower(outcome) = residency.begin_load("llm", Role::Language) else {
            panic!("follower");
        };
        drop(ticket);
        assert!(wait_for_load(outcome).await.is_err());
        assert!(!residency.cancel_load("llm"));
    }
}
