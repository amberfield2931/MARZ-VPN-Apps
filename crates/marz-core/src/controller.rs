//! The app's behaviour, independent of any window: RC6 MarzViewModel for the desktop. The UI only reads
//! `view()` and calls actions, so all of this runs under test without a display.
//!
//! The rule the owner cares about most: the VPN switch is the user's. Lost networks and engine exits never
//! turn it off (the helper keeps retrying); only the user's button, or the end of the session, does. What the
//! connection really does is shown separately: `traffic` comes from real checks through the tunnel.
use crate::api::{ApiError, AppApi, CodeEntry, LoginProgress, TelegramFlow, TelegramLogin};
use crate::catalog::{self, Plan};
use crate::checkout;
use crate::helper_client::{HelperClient, HelperError};
use crate::model::{migrate_choice, Account, Server, Subscription};
use crate::prefs::{Prefs, PrefsFile};
use crate::http::Endpoint;
use crate::tunnel_check::{self, CheckResult};
use crate::updates;
use crate::vault;
use marz_engine::ipc::{EngineState, KillSwitch, Session, Status, PROTOCOL};
use marz_engine::{EngineRequest, AUTO_TAG};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

pub const EMAIL_RESEND_SECS: i64 = 60;
const STATUS_POLL: Duration = Duration::from_millis(1000);
const SYNC_EVERY: Duration = Duration::from_secs(15 * 60);
/// Lets the app settle first; the check is not worth competing with the start.
const UPDATE_CHECK_DELAY: Duration = Duration::from_secs(5);
const SYNC_MIN_GAP: Duration = Duration::from_secs(60);
const PAYMENT_WATCH: Duration = Duration::from_secs(20);
/// Longer than the service needs to end an engine and take its block down (about 6 s, 10 s at worst). A service that
/// has not answered by then is reported to the user; the app does not close on a guess.
const QUIT_WAIT: Duration = Duration::from_secs(30);
/// The service restarts itself within about a second. Only a longer silence is a failure.
const QUIT_HELPER_BACK: Duration = Duration::from_secs(5);
const QUIT_POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TelegramUi {
    Idle,
    Starting,
    Waiting { telegram_url: String, match_code: String, expires_at: i64 },
    /// The code flow: the page on marzvpn.com, the code from the bot. The page link (it carries the browser-claim
    /// secret) is never part of the view; `telegram_open_page` hands it to the shell.
    Code {
        #[serde(rename = "ref")]
        reference: String,
        /// t.me/<bot>?start=login_<REF>, for a computer with Telegram; empty if the server gave none.
        telegram_url: String,
        expires_at: i64,
        /// waiting | page_opened | code_requested | code_sent | delivery_failed
        progress: String,
        attempts_left: Option<u32>,
        /// The page link has the one shape the app opens.
        can_open_page: bool,
        /// The last confirm poll could not reach the App API; the request is kept and polling goes on.
        offline: bool,
        /// A code typed in the app is being checked.
        busy: bool,
        /// The last in-app entry's refusal: invalid_code, code_expired, code_not_requested, network, ...
        error: Option<String>,
    },
    Failed { code: String },
}

impl TelegramUi {
    fn waiting(l: &TelegramLogin) -> Self {
        match l.flow {
            TelegramFlow::Classic => TelegramUi::Waiting { telegram_url: l.telegram_url.clone(), match_code: l.match_code.clone(), expires_at: l.expires_at },
            TelegramFlow::Code => TelegramUi::Code {
                reference: l.reference.clone(),
                telegram_url: l.telegram_url.clone(),
                expires_at: l.expires_at,
                progress: "waiting".into(),
                attempts_left: None,
                can_open_page: crate::links::is_device_page(&l.verification_url),
                offline: false,
                busy: false,
                error: None,
            },
        }
    }

    fn is_waiting(&self) -> bool {
        matches!(self, TelegramUi::Waiting { .. } | TelegramUi::Code { .. })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EmailUi {
    EnterEmail,
    Sending,
    EnterCode { email: String, sent_at: i64, busy: bool, error: Option<String> },
    Failed { code: String },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CheckoutUi {
    Idle,
    Requesting,
    Opened { channel: String, profile_id: String, operation_id: String, order: String, checking: bool },
    Confirmed,
    Failed { problem: String, action: String, source: Option<String>, has_profiles: bool },
}

/// Quit from the tray. The window shows this; closing the window with its cross has nothing to do with it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum QuitUi {
    Idle,
    /// Asking the service what state things are really in. Nothing to show yet.
    Checking,
    /// The VPN is on, connecting, or its block is up: the user decides. Nothing has been changed.
    Confirm,
    Disconnecting,
    /// The VPN could not be confirmed off, so the app stayed open and says so.
    Failed { code: String },
}

/// What one answer of the service means for a Quit in progress.
#[derive(Debug, PartialEq, Eq)]
enum QuitStep {
    Done,
    Wait,
    Failed(String),
}

fn quit_step(s: &Status) -> QuitStep {
    // Someone else's session: not this user's to end, and the service would refuse. It goes on as before.
    if s.session == Session::Other {
        return QuitStep::Done;
    }
    // The service reports Stopped only after the engine, its routes and DNS guard are gone and the block is down.
    if s.state == EngineState::Stopped && !s.wanted && s.kill_switch == KillSwitch::Off {
        return QuitStep::Done;
    }
    if s.error.as_deref() == Some("killswitch_remove_failed") {
        return QuitStep::Failed("killswitch_remove_failed".into());
    }
    QuitStep::Wait
}

/// What the tray does after a Quit was chosen.
#[derive(Debug, PartialEq, Eq)]
pub enum QuitStart {
    /// Nothing of this user's is active, as the service confirmed: the app may close with no question.
    Close,
    /// The window has something to show: the question or the error.
    Show,
    /// A Quit is already being worked on.
    Busy,
}

/// The update check as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateUi {
    Idle,
    Checking,
    Latest,
    Available { version: String },
    Failed,
}

/// Where the plans come from: the App API's public catalog, replaced in tests.
pub type CatalogSource = Arc<dyn Fn() -> Result<Value, ()> + Send + Sync>;

/// Where the manifest comes from: one small public file, replaced in tests.
pub type UpdateSource = Arc<dyn Fn() -> Result<Vec<u8>, ()> + Send + Sync>;

fn production_update_source() -> UpdateSource {
    Arc::new(|| {
        #[cfg(feature = "lab")]
        let endpoint = std::env::var("MARZ_UPDATE_URL").map_err(|_| ()).and_then(|url| Endpoint::parse_with(&url, crate::tls::client_config().map_err(|_| ())?).map_err(|_| ()))?;
        #[cfg(not(feature = "lab"))]
        let endpoint = Endpoint::parse(updates::SITE).map_err(|_| ())?;
        updates::fetch(&endpoint)
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub signed_in: bool,
    pub account: Option<Account>,
    pub subscription: Option<Subscription>,
    pub engine: String,
    /// The user's switch.
    pub wanted: bool,
    pub engine_error: Option<String>,
    pub restarts: u32,
    /// The firewall block is up: off | armed. While armed and not connected, the internet is blocked.
    pub kill_switch: String,
    /// none | mine | other: "other" means another user of this computer turned the VPN on.
    pub session: String,
    pub helper_ok: bool,
    /// The service is not the version this app shipped with: a damaged install that must not start a tunnel.
    pub helper_mismatch: bool,
    pub storage_ok: bool,
    /// A config is installed: the button can connect.
    pub config_ready: bool,
    pub active_route: Option<String>,
    /// unknown | ok | lost | dns | no_network
    pub traffic: String,
    pub live_ms: Option<u32>,
    pub servers: Vec<Server>,
    pub from_account: bool,
    pub choice: Option<String>,
    pub route_missing: bool,
    pub availability: BTreeMap<String, String>,
    pub sync_error: Option<String>,
    pub syncing: bool,
    pub telegram: TelegramUi,
    pub email: EmailUi,
    pub checkout: CheckoutUi,
    pub quit: QuitUi,
    pub update: UpdateUi,
    /// The plans to offer, already checked (catalog.rs). Never empty: built-in Basic at worst.
    pub catalog: Vec<Plan>,
    /// server | cached | builtin
    pub catalog_source: String,
    pub prefs: Prefs,
    pub version: String,
    pub is_test_build: bool,
    /// windows | linux: only for text that must name a system command.
    pub platform: String,
}

struct Inner {
    view: View,
    last_request: Option<(String, String, Option<String>, String)>,
}

pub struct Controller {
    api: AppApi,
    helper: HelperClient,
    prefs_file: PrefsFile,
    inner: Mutex<Inner>,
    on_change: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    visible: AtomicBool,
    telegram_epoch: AtomicU64,
    /// One Telegram request at a time to the App API: the confirm poll and a code typed in the app never overlap,
    /// so whichever finishes the sign-in, the other sees the changed epoch and stops quietly.
    telegram_lock: Mutex<()>,
    route_epoch: AtomicU64,
    check_epoch: AtomicU64,
    last_sync: Mutex<Option<Instant>>,
    sync_lock: Mutex<()>,
    /// True from the moment Quit begins: nothing may turn the tunnel on or change it. Held across each such request, so
    /// one already on its way finishes before Quit sends its Stop, and none can arrive after it.
    quit_closed: Mutex<bool>,
    me: Mutex<Weak<Controller>>,
    update_source: Mutex<UpdateSource>,
    update_busy: AtomicBool,
    catalog_source: Mutex<Option<CatalogSource>>,
    catalog_busy: AtomicBool,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A wrong helper is a damaged install. Windows checks the exact version, since its parts always ship together; a Linux
/// package may carry a helper unchanged from an earlier build, so there only the protocol has to match.
fn helper_mismatch(s: &Status, app_version: &str) -> bool {
    versions_differ(s.protocol, &s.version, app_version, cfg!(windows))
}

fn versions_differ(protocol: u32, helper: &str, app: &str, exact: bool) -> bool {
    protocol != PROTOCOL || (exact && helper != app)
}

fn engine_name(s: EngineState) -> &'static str {
    match s {
        EngineState::Stopped => "disconnected",
        EngineState::Starting => "connecting",
        EngineState::Running => "connected",
        EngineState::Stopping => "disconnecting",
    }
}

fn tag_of(choice: Option<&str>) -> String {
    choice.map_or_else(|| AUTO_TAG.to_string(), |id| format!("srv-{id}"))
}

impl Controller {
    pub fn new(api: AppApi, helper: HelperClient, data_dir: &std::path::Path, version: &str, is_test_build: bool) -> Arc<Self> {
        let prefs_file = PrefsFile::new(data_dir);
        let prefs = prefs_file.load();
        let signed_in = api.is_signed_in();
        let storage_ok = api.vault().usable();
        let (account, subscription) = api.offline_snapshot().map_or((None, None), |(a, s)| (Some(a), Some(s)));
        let cached_routes = if signed_in { prefs.routes.clone() } else { None };
        // A version found earlier stays on show between the daily checks, unless this app is already that version or newer.
        let update = prefs.update_latest.as_deref().filter(|l| updates::is_newer(l, version) == Some(true)).map_or(UpdateUi::Idle, |l| UpdateUi::Available { version: l.to_string() });
        // The last catalog the server gave, checked again by today's rules; else Basic only.
        let cached = prefs.catalog.as_ref().map(catalog::parse).filter(|p| !p.is_empty());
        let (plans, plans_source) = cached.map_or_else(|| (catalog::builtin(), "builtin"), |p| (p, "cached"));
        let view = View {
            signed_in,
            account,
            subscription,
            engine: "unknown".into(),
            wanted: false,
            engine_error: None,
            restarts: 0,
            kill_switch: "off".into(),
            session: "none".into(),
            helper_ok: true,
            helper_mismatch: false,
            storage_ok,
            config_ready: api.vault().get(vault::ENGINE_CONFIG).is_some(),
            active_route: None,
            traffic: "unknown".into(),
            live_ms: None,
            from_account: cached_routes.is_some(),
            servers: cached_routes.unwrap_or_default(),
            choice: prefs.server.clone(),
            route_missing: false,
            availability: BTreeMap::new(),
            sync_error: None,
            syncing: false,
            telegram: TelegramUi::Idle,
            email: EmailUi::EnterEmail,
            checkout: CheckoutUi::Idle,
            quit: QuitUi::Idle,
            update,
            catalog: plans,
            catalog_source: plans_source.into(),
            prefs,
            version: version.to_string(),
            is_test_build,
            platform: if cfg!(windows) { "windows" } else { "linux" }.to_string(),
        };
        let c = Arc::new(Controller {
            api,
            helper,
            prefs_file,
            inner: Mutex::new(Inner { view, last_request: None }),
            on_change: Mutex::new(None),
            visible: AtomicBool::new(true),
            telegram_epoch: AtomicU64::new(0),
            telegram_lock: Mutex::new(()),
            route_epoch: AtomicU64::new(0),
            check_epoch: AtomicU64::new(0),
            last_sync: Mutex::new(None),
            sync_lock: Mutex::new(()),
            quit_closed: Mutex::new(false),
            me: Mutex::new(Weak::new()),
            update_source: Mutex::new(production_update_source()),
            update_busy: AtomicBool::new(false),
            catalog_source: Mutex::new(None),
            catalog_busy: AtomicBool::new(false),
        });
        *c.me.lock().unwrap() = Arc::downgrade(&c);
        c
    }

    /// Starts the background loops. Separate from `new` so tests can drive single steps.
    pub fn start(self: &Arc<Self>) {
        self.background(|c| loop {
            c.poll_helper();
            std::thread::sleep(STATUS_POLL);
        });
        self.background(|c| loop {
            let connected = c.read(|v| v.engine == "connected");
            if connected && c.visible.load(Ordering::SeqCst) {
                c.check_tunnel();
            }
            let wait = if c.read(|v| matches!(v.traffic.as_str(), "lost" | "dns" | "no_network")) { 15 } else { 30 };
            let mut slept = 0;
            // Woken early when the engine connects, so the first result comes quickly.
            while slept < wait && (c.read(|v| v.engine == "connected") == connected) {
                std::thread::sleep(Duration::from_secs(1));
                slept += 1;
            }
        });
        self.background(|c| loop {
            if c.api.is_signed_in() {
                c.api.deliver_pending_cancellations();
                c.sync_now();
            }
            let started = Instant::now();
            while started.elapsed() < SYNC_EVERY {
                std::thread::sleep(PAYMENT_WATCH);
                if c.read(|v| matches!(v.checkout, CheckoutUi::Opened { .. })) {
                    c.sync_now();
                }
            }
        });
        // A request from before a restart keeps going; the page is not opened again by itself.
        if self.api.pending_telegram_login().is_some() {
            self.telegram_resume();
        }
        self.background(|c| c.refresh_catalog());
        self.background(|c| {
            std::thread::sleep(UPDATE_CHECK_DELAY);
            c.auto_update_check(unix_now());
        });
    }

    /// At start and each time Plans opens. A catalog with nothing valid in it changes nothing: what was shown stays.
    pub fn catalog_refresh(self: &Arc<Self>) {
        self.background(|c| c.refresh_catalog());
    }

    pub fn refresh_catalog(&self) {
        if self.catalog_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let source = self.catalog_source.lock().unwrap().clone();
        let answer = match source {
            Some(f) => f(),
            None => self.api.catalog().map_err(|_| ()),
        };
        if let Ok(raw) = answer {
            let plans = catalog::parse(&raw);
            if !plans.is_empty() {
                self.change(|v| {
                    v.catalog = plans;
                    v.catalog_source = "server".into();
                    v.prefs.catalog = Some(raw);
                });
                self.save_prefs();
            }
        }
        self.catalog_busy.store(false, Ordering::SeqCst);
    }

    /// Tests only: the catalog comes from here instead of the App API.
    pub fn set_catalog_source(&self, source: CatalogSource) {
        *self.catalog_source.lock().unwrap() = Some(source);
    }

    /// The Settings button.
    pub fn check_updates(self: &Arc<Self>) {
        self.background(|c| c.run_update_check(true, unix_now()));
    }

    /// Once at start, at most once in 24 hours. Quiet: a failure shows nothing until the user asks.
    pub fn auto_update_check(&self, now: i64) {
        if updates::due(self.read(|v| v.prefs.update_checked_at), now) {
            self.run_update_check(false, now);
        }
    }

    /// Reads the manifest and reports. Touches neither the helper nor the tunnel: with the VPN on the file comes through it, and
    /// while the Kill Switch blocks the network the check simply fails.
    fn run_update_check(&self, by_user: bool, now: i64) {
        if self.update_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        self.change(|v| {
            v.prefs.update_checked_at = now;
            if by_user {
                v.update = UpdateUi::Checking;
            }
        });
        self.save_prefs();
        let source = self.update_source.lock().unwrap().clone();
        let (platform, current) = self.read(|v| (v.platform.clone(), v.version.clone()));
        let found = source().ok().and_then(|body| updates::latest_for(&body, &platform)).and_then(|latest| Some((updates::is_newer(&latest, &current)?, latest)));
        self.change(|v| match found {
            Some((true, latest)) => {
                v.prefs.update_latest = Some(latest.clone());
                v.update = UpdateUi::Available { version: latest };
            }
            Some((false, _)) => {
                v.prefs.update_latest = None;
                v.update = UpdateUi::Latest;
            }
            None if by_user => v.update = UpdateUi::Failed,
            None => {}
        });
        self.save_prefs();
        self.update_busy.store(false, Ordering::SeqCst);
    }

    /// Tests only: the file comes from here instead of the site.
    pub fn set_update_source(&self, source: UpdateSource) {
        *self.update_source.lock().unwrap() = source;
    }

    fn background(self: &Arc<Self>, f: impl FnOnce(Arc<Controller>) + Send + 'static) {
        let c = self.clone();
        std::thread::spawn(move || f(c));
    }

    pub fn set_on_change(&self, f: Box<dyn Fn() + Send + Sync>) {
        *self.on_change.lock().unwrap() = Some(f);
    }

    pub fn view(&self) -> View {
        self.inner.lock().unwrap().view.clone()
    }

    pub fn view_json(&self) -> Value {
        serde_json::to_value(self.view()).unwrap_or(Value::Null)
    }

    fn read<T>(&self, f: impl FnOnce(&View) -> T) -> T {
        f(&self.inner.lock().unwrap().view)
    }

    fn change(&self, f: impl FnOnce(&mut View)) {
        {
            let mut g = self.inner.lock().unwrap();
            f(&mut g.view);
        }
        if let Some(cb) = self.on_change.lock().unwrap().as_ref() {
            cb();
        }
    }

    fn save_prefs(&self) {
        let prefs = self.read(|v| v.prefs.clone());
        self.prefs_file.save(&prefs);
    }

    // ---- helper -------------------------------------------------------------------------------------

    fn apply_status(&self, r: Result<Status, HelperError>) {
        match r {
            Ok(s) => {
                let engine = engine_name(s.state);
                let kill_switch = if s.kill_switch == KillSwitch::Armed { "armed" } else { "off" };
                let session = match s.session {
                    Session::None => "none",
                    Session::Mine => "mine",
                    Session::Other => "other",
                };
                let mismatch = helper_mismatch(&s, self.read(|v| v.version.clone()).as_str());
                if s.needs_request && !mismatch {
                    self.resume_tunnel();
                }
                let same = self.read(|v| {
                    v.helper_ok
                        && v.helper_mismatch == mismatch
                        && v.engine == engine
                        && v.wanted == s.wanted
                        && v.active_route == s.active
                        && v.engine_error == s.error
                        && v.restarts == s.restarts
                        && v.kill_switch == kill_switch
                        && v.session == session
                });
                if same {
                    return;
                }
                let was_connected = self.read(|v| v.engine == "connected");
                self.change(|v| {
                    v.helper_ok = true;
                    v.helper_mismatch = mismatch;
                    v.engine = engine.to_string();
                    v.wanted = s.wanted;
                    v.active_route = s.active.clone();
                    v.engine_error = s.error.clone();
                    v.restarts = s.restarts;
                    v.kill_switch = kill_switch.to_string();
                    v.session = session.to_string();
                    if engine != "connected" {
                        v.traffic = "unknown".into();
                        v.live_ms = None;
                        v.availability.clear();
                    }
                });
                if was_connected != (engine == "connected") {
                    self.check_epoch.fetch_add(1, Ordering::SeqCst);
                }
            }
            Err(HelperError::Unreachable) => {
                // Without the service no state is known: nothing pretends to be connected.
                let same = self.read(|v| !v.helper_ok);
                if !same {
                    self.change(|v| {
                        v.helper_ok = false;
                        v.engine = "unknown".into();
                        v.traffic = "unknown".into();
                        v.live_ms = None;
                        v.active_route = None;
                    });
                }
            }
            Err(HelperError::Refused(code)) => self.change(|v| v.engine_error = Some(code)),
        }
    }

    pub fn poll_helper(&self) {
        self.apply_status(self.helper.status());
    }

    /// The helper restarted (or the computer did) with the switch ON. It keeps blocking but holds no
    /// credentials, so it asks. If there is nothing to send it keeps blocking, and the UI offers OFF.
    fn resume_tunnel(&self) {
        let Some(request) = self.request_for_choice() else { return };
        // Only a block left up asks for this, so the tunnel comes back protected whatever the setting says.
        if let Some(Err(HelperError::Refused(code))) = self.unless_quitting(|| self.helper.start(request, true)) {
            self.change(|v| v.engine_error = Some(code));
        }
    }

    fn request_for_choice(&self) -> Option<EngineRequest> {
        let mut request = self.stored_request()?;
        let choice = self.read(|v| v.choice.clone());
        let tag = tag_of(choice.as_deref());
        if tag == AUTO_TAG || request.routes.iter().any(|r| r.tag == tag) {
            request.selected = tag;
        }
        Some(request)
    }

    /// Asks the service whether this computer is blocked because the switch was left ON. For a launch at
    /// login: not blocked means there is nothing for the app to do.
    pub fn helper_blocking(helper: &HelperClient) -> bool {
        matches!(helper.status(), Ok(s) if s.kill_switch == KillSwitch::Armed)
    }

    fn stored_request(&self) -> Option<EngineRequest> {
        self.api.vault().get(vault::ENGINE_CONFIG).and_then(|v| serde_json::from_value(v).ok())
    }

    fn store_request(&self, r: Option<&EngineRequest>) -> bool {
        let saved = self.api.vault().put(vault::ENGINE_CONFIG, r.and_then(|x| serde_json::to_value(x).ok()));
        let ready = self.api.vault().get(vault::ENGINE_CONFIG).is_some();
        self.change(|v| v.config_ready = ready);
        saved
    }

    /// The big button. Connected or connecting (including waiting to reconnect): off. Off: on.
    pub fn toggle(&self) {
        match self.read(|v| v.engine.clone()).as_str() {
            "connected" | "connecting" | "disconnecting" => {
                let r = self.helper.stop();
                self.apply_status(r);
            }
            "disconnected" => {
                if self.read(|v| v.helper_mismatch) {
                    return;
                }
                let Some(request) = self.request_for_choice() else { return };
                self.change(|v| v.engine_error = None);
                let kill_switch = self.read(|v| v.prefs.kill_switch);
                if let Some(r) = self.unless_quitting(|| self.helper.start(request, kill_switch)) {
                    self.apply_status(r);
                }
            }
            _ => {}
        }
    }

    /// A request that could turn the tunnel on or restart it. None: Quit has begun, and it was not sent.
    fn unless_quitting<T>(&self, send: impl FnOnce() -> T) -> Option<T> {
        let closed = self.quit_closed.lock().unwrap();
        if *closed {
            return None;
        }
        Some(send())
    }

    /// The tray's Quit. Asks the service, never the last known view, because a block can be up with no tunnel. Only its
    /// word that everything is off closes the app; anything else changes nothing and goes to the user.
    pub fn begin_quit(self: &Arc<Self>) -> QuitStart {
        {
            let mut g = self.inner.lock().unwrap();
            match g.view.quit {
                QuitUi::Checking | QuitUi::Disconnecting => return QuitStart::Busy,
                QuitUi::Confirm | QuitUi::Failed { .. } => return QuitStart::Show,
                QuitUi::Idle => g.view.quit = QuitUi::Checking,
            }
        }
        // Closed until the answer: a Connect already on its way is seen, and none can follow it.
        *self.quit_closed.lock().unwrap() = true;
        let (tx, rx) = std::sync::mpsc::channel();
        self.background(move |c| {
            let _ = tx.send(c.quit_check(QUIT_HELPER_BACK));
        });
        let answer = rx.recv_timeout(QUIT_HELPER_BACK + Duration::from_secs(2)).unwrap_or_else(|_| Err("quit_timeout".to_string()));
        match answer {
            Ok(true) => QuitStart::Close,
            Ok(false) => {
                // The question is open for as long as the user likes, and the VPN works normally meanwhile.
                *self.quit_closed.lock().unwrap() = false;
                self.change(|v| v.quit = QuitUi::Confirm);
                QuitStart::Show
            }
            Err(code) => {
                self.change(|v| v.quit = QuitUi::Failed { code });
                QuitStart::Show
            }
        }
    }

    /// Ok(true): all off. Ok(false): something is active. Err: the service cannot tell, and the state stays unknown.
    fn quit_check(&self, silence: Duration) -> Result<bool, String> {
        let begun = Instant::now();
        loop {
            let answer = self.helper.status();
            self.apply_status(answer.clone());
            match answer {
                Ok(s) => return Ok(quit_step(&s) == QuitStep::Done),
                Err(HelperError::Refused(code)) => return Err(code),
                Err(HelperError::Unreachable) if begun.elapsed() >= silence => return Err("helper_unreachable".to_string()),
                Err(HelperError::Unreachable) => std::thread::sleep(QUIT_POLL),
            }
        }
    }

    /// Quit from the tray: the big button's Stop, then the service's word that the network is back. Ok means the app may
    /// close. Err leaves it open with the reason in `quit`. None: a Quit is already running, and this one does nothing.
    /// A hung service cannot hold it past QUIT_WAIT.
    pub fn disconnect_for_quit(self: &Arc<Self>) -> Option<Result<(), String>> {
        self.disconnect_for_quit_within(QUIT_WAIT)
    }

    fn disconnect_for_quit_within(self: &Arc<Self>, limit: Duration) -> Option<Result<(), String>> {
        {
            let mut g = self.inner.lock().unwrap();
            if g.view.quit == QuitUi::Disconnecting {
                return None;
            }
            g.view.quit = QuitUi::Disconnecting;
        }
        if let Some(cb) = self.on_change.lock().unwrap().as_ref() {
            cb();
        }
        *self.quit_closed.lock().unwrap() = true;
        let (tx, rx) = std::sync::mpsc::channel();
        self.background(move |c| {
            let _ = tx.send(c.quit_steps(limit));
        });
        // A little past the steps' own limit: this one is only for a request to the service that hangs.
        let result = rx.recv_timeout(limit + Duration::from_secs(2)).unwrap_or_else(|_| Err("quit_timeout".to_string()));
        if let Err(code) = &result {
            self.change(|v| v.quit = QuitUi::Failed { code: code.clone() });
        }
        Some(result)
    }

    fn quit_steps(&self, limit: Duration) -> Result<(), String> {
        let begun = Instant::now();
        let mut stop_sent = false;
        let mut silent_since: Option<Instant> = None;
        while begun.elapsed() < limit {
            let answer = self.helper.status();
            self.apply_status(answer.clone());
            match answer {
                Ok(s) => {
                    silent_since = None;
                    match quit_step(&s) {
                        QuitStep::Done => return Ok(()),
                        // An error from before this attempt says nothing yet: Stop clears it and tries again.
                        QuitStep::Failed(code) if stop_sent => return Err(code),
                        QuitStep::Wait if stop_sent => {}
                        QuitStep::Wait | QuitStep::Failed(_) => {
                            let r = self.helper.stop();
                            self.apply_status(r.clone());
                            match r {
                                Ok(_) => stop_sent = true,
                                Err(HelperError::Unreachable) => {}
                                Err(HelperError::Refused(code)) => return Err(code),
                            }
                        }
                    }
                }
                Err(HelperError::Unreachable) => {
                    // It may have restarted and forgotten a Stop: the next answer gets one again.
                    stop_sent = false;
                    if silent_since.get_or_insert_with(Instant::now).elapsed() >= QUIT_HELPER_BACK.min(limit / 2) {
                        return Err("helper_unreachable".to_string());
                    }
                }
                Err(HelperError::Refused(code)) => return Err(code),
            }
            std::thread::sleep(QUIT_POLL);
        }
        Err("quit_timeout".to_string())
    }

    /// "Cancel" in the question, or "back to the app" in the error: everything works as before, and the state shown is the real one.
    pub fn quit_cancel(&self) {
        if !self.quit_waits_for_user() {
            return;
        }
        *self.quit_closed.lock().unwrap() = false;
        self.change(|v| v.quit = QuitUi::Idle);
    }

    /// The question or the error is on screen: only then may a click from the window turn the VPN off.
    pub fn quit_waits_for_user(&self) -> bool {
        matches!(self.read(|v| v.quit.clone()), QuitUi::Confirm | QuitUi::Failed { .. })
    }

    /// Settings. Refused unless the VPN is fully off, so a running tunnel never changes mode.
    pub fn set_kill_switch(&self, on: bool) -> bool {
        let off = self.read(|v| v.helper_ok && v.engine == "disconnected" && !v.wanted);
        if !off {
            return false;
        }
        self.change(|v| v.prefs.kill_switch = on);
        self.save_prefs();
        true
    }

    /// Settings: only after the user confirmed. Ok(false) means the service is not reachable, or this is another
    /// user's session: the caller has to run the recovery with the system's own administrator prompt.
    pub fn emergency_off(&self) -> Result<bool, String> {
        match self.helper.emergency_off() {
            Ok(s) => {
                self.apply_status(Ok(s));
                Ok(true)
            }
            Err(HelperError::Unreachable) => Ok(false),
            Err(HelperError::Refused(code)) if code == marz_engine::auth::NOT_OWNER => Ok(false),
            Err(HelperError::Refused(code)) => Err(code),
        }
    }

    /// After the recovery ran with administrator rights: did it really end the block? The service answers
    /// within a couple of seconds. If it cannot be asked, only the program's own exit code is known.
    pub fn block_is_gone(&self) -> bool {
        for _ in 0..12 {
            match self.helper.status() {
                Ok(s) if s.kill_switch == KillSwitch::Off => {
                    self.apply_status(Ok(s));
                    return true;
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(500)),
                Err(_) => return true,
            }
        }
        false
    }

    // ---- account sync (RC6 syncNow) ------------------------------------------------------------------

    /// Window came to the front (RC6 onForeground): checks run only then, and data refreshes at most once a minute.
    pub fn on_visible(self: &Arc<Self>, visible: bool) {
        self.visible.store(visible, Ordering::SeqCst);
        if !visible {
            return;
        }
        self.background(|c| {
            c.api.deliver_pending_cancellations();
            let due = c.last_sync.lock().unwrap().is_none_or(|t| t.elapsed() >= SYNC_MIN_GAP);
            if due {
                c.sync_now();
            }
        });
    }

    pub fn sync(self: &Arc<Self>) {
        self.background(|c| c.sync_now());
    }

    pub fn sync_now(&self) {
        let Ok(_one_at_a_time) = self.sync_lock.try_lock() else { return };
        if !self.api.is_signed_in() {
            return;
        }
        *self.last_sync.lock().unwrap() = Some(Instant::now());
        self.change(|v| v.syncing = true);
        self.sync_inner();
        self.change(|v| v.syncing = false);
    }

    fn sync_inner(&self) {
        let account = match self.api.account() {
            Ok(a) => a,
            Err(e) => return self.handle_error(e),
        };
        let sub = match self.api.subscription() {
            Ok(s) => s,
            Err(e) => return self.handle_error(e),
        };
        let can_connect = sub.can_connect;
        self.change(|v| {
            v.signed_in = true;
            v.account = Some(account);
            v.subscription = Some(sub);
        });
        self.check_payment();
        let routes = self.api.servers().ok();
        let known = routes.as_ref().is_some_and(|r| !r.is_empty());
        if let Some(list) = routes.filter(|r| !r.is_empty()) {
            let old = self.read(|v| v.servers.clone());
            let migrated = self.read(|v| v.choice.clone()).and_then(|id| migrate_choice(&id, &old, &list));
            self.change(|v| {
                if let Some(m) = migrated {
                    v.choice = Some(m.clone());
                    v.prefs.server = Some(m);
                }
                v.servers = list.clone();
                v.from_account = true;
                v.prefs.routes = Some(list);
            });
            self.save_prefs();
        }
        if can_connect {
            if let Err(code) = self.install_config(known) {
                self.change(|v| v.sync_error = Some(code));
                return;
            }
        } else {
            // No active plan: the engine must not keep an old config of this account.
            self.store_request(None);
        }
        self.change(|v| v.sync_error = None);
    }

    /// A saved route the account no longer offers is reported and the installed config kept: the VPN is
    /// never moved to another route (or to Auto) without the user choosing it.
    fn install_config(&self, routes_known: bool) -> Result<(), String> {
        let chosen = self.read(|v| v.choice.clone());
        if let Some(id) = &chosen {
            if self.read(|v| v.servers.iter().all(|s| &s.id != id)) {
                if routes_known {
                    self.change(|v| v.route_missing = true);
                }
                return Ok(());
            }
        }
        self.change(|v| v.route_missing = false);
        let text = match self.api.vpn_config(chosen.as_deref()) {
            Ok(t) => t,
            Err(e) => {
                self.handle_error(e.clone());
                return if e.code == "signed_out" { Ok(()) } else { Err(e.code) };
            }
        };
        if self.read(|v| v.choice != chosen) {
            return Ok(()); // the user picked another route meanwhile
        }
        let request = EngineRequest::from_api_config(&text).map_err(|_| "config".to_string())?;
        let old = self.stored_request();
        let material_change = old.as_ref().is_none_or(|o| o.material() != request.material());
        if !self.store_request(Some(&request)) {
            return Err("storage_unavailable".into());
        }
        // Only a real change restarts a running VPN; the refreshed file is used at the next connect.
        if material_change && old.is_some() && self.read(|v| v.engine == "connected" && v.wanted) {
            if let Some(r) = self.unless_quitting(|| self.helper.replace(request)) {
                self.apply_status(r);
            }
        }
        Ok(())
    }

    fn handle_error(&self, e: ApiError) {
        if e.code == "signed_out" {
            // The server ended the session. That is not the user's OFF: the switch stays as it is, and the
            // big button, which is still on the home screen when signed out, turns it off.
            return self.sign_out_locally(false);
        }
        // API unreachable: keep showing the last known account; the installed config still connects.
        let snapshot = if self.read(|v| v.account.is_none()) { self.api.offline_snapshot() } else { None };
        self.change(|v| {
            v.sync_error = Some(e.code.clone());
            if let Some((a, s)) = snapshot {
                v.account = Some(a);
                v.subscription = Some(s);
            }
        });
    }

    fn sign_out_locally(&self, user_asked: bool) {
        if user_asked && self.read(|v| v.wanted) {
            let r = self.helper.stop();
            self.apply_status(r);
        }
        self.store_request(None);
        self.change(|v| {
            v.signed_in = false;
            v.account = None;
            v.subscription = None;
            v.servers.clear();
            v.from_account = false;
            v.route_missing = false;
            v.prefs.routes = None;
            if !matches!(v.checkout, CheckoutUi::Failed { .. }) {
                v.checkout = CheckoutUi::Idle;
            }
        });
        self.inner.lock().unwrap().last_request = None;
        self.save_prefs();
    }

    pub fn logout(self: &Arc<Self>) {
        self.background(|c| {
            c.api.logout();
            c.sign_out_locally(true);
        });
    }

    // ---- routes -------------------------------------------------------------------------------------

    /// A route switch is local: the saved config changes and the running engine switches in place. Only a
    /// route the installed config does not have needs the account's config.
    pub fn select_server(self: &Arc<Self>, choice: Option<String>) {
        self.change(|v| {
            v.choice = choice.clone();
            v.prefs.server = choice.clone();
            v.route_missing = false;
        });
        self.save_prefs();
        self.background(move |c| {
            let tag = tag_of(choice.as_deref());
            if let Some(mut request) = c.stored_request() {
                if tag == AUTO_TAG || request.routes.iter().any(|r| r.tag == tag) {
                    request.selected = tag.clone();
                    c.store_request(Some(&request));
                    if c.read(|v| v.engine == "connected") {
                        match c.helper.select(&tag) {
                            Ok(s) => c.apply_status(Ok(s)),
                            Err(_) => {
                                if let Some(r) = c.unless_quitting(|| c.helper.replace(request)) {
                                    c.apply_status(r);
                                }
                            }
                        }
                    }
                    return;
                }
            }
            if let Err(code) = c.install_config(c.read(|v| v.from_account)) {
                c.change(|v| v.sync_error = Some(code));
            }
        });
    }

    /// Once per opening of the route list, only while connected: each route is tested on its own, twice
    /// before it is called failed. Never restarts or switches the VPN. (RC6 RouteCheck, without its cache.)
    pub fn start_route_check(self: &Arc<Self>) {
        if !self.read(|v| v.engine == "connected") {
            return;
        }
        let epoch = self.route_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.change(|v| v.availability.clear());
        self.background(move |c| {
            let ids: Vec<String> = c.read(|v| v.servers.iter().map(|s| s.id.clone()).collect());
            for id in ids {
                if c.route_epoch.load(Ordering::SeqCst) != epoch || c.read(|v| v.engine != "connected") {
                    return;
                }
                let tag = format!("srv-{id}");
                let works = (0..2).any(|_| matches!(c.helper.test_route(&tag), Ok(Some(_))));
                if c.route_epoch.load(Ordering::SeqCst) != epoch {
                    return;
                }
                c.change(|v| {
                    v.availability.insert(id.clone(), if works { "ok" } else { "failed" }.into());
                });
            }
        });
    }

    pub fn stop_route_check(&self) {
        self.route_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// One check through the tunnel. A single failure only hides the delay; a loss of data is shown after
    /// two failures in a row. Never disconnects, reconnects or switches the route.
    pub fn check_tunnel(&self) {
        let epoch = self.check_epoch.load(Ordering::SeqCst);
        let result = tunnel_check::run();
        self.apply_check(epoch, result, tunnel_check::underlying_network().is_some());
    }

    fn apply_check(&self, epoch: u64, result: CheckResult, online: bool) {
        if epoch != self.check_epoch.load(Ordering::SeqCst) || self.read(|v| v.engine != "connected") {
            return;
        }
        match result {
            CheckResult::Ok(ms) => {
                FAILURES.store(0, Ordering::SeqCst);
                self.change(|v| {
                    v.live_ms = ms;
                    v.traffic = "ok".into();
                });
            }
            CheckResult::Failed { dns } => {
                let failures = FAILURES.fetch_add(1, Ordering::SeqCst) + 1;
                self.change(|v| {
                    v.live_ms = None;
                    if failures >= 2 {
                        // No underlying network already explains a failed resolve, so blame DNS only while
                        // the machine is online. Either state clears itself on the next successful check.
                        v.traffic = if !online { "no_network" } else if dns { "dns" } else { "lost" }.into();
                    }
                });
            }
        }
    }

    // ---- Telegram -----------------------------------------------------------------------------------

    /// Classic: the number comes first; Telegram opens only on the user's button, so the number can be read.
    /// Code flow: returns the sign-in page for the shell to open now, on this same button press. Only a link of the
    /// exact marzvpn.com/device shape is returned; it is kept in the vault with the request, never in the view.
    pub fn telegram_start(self: &Arc<Self>, locale: &str) -> Option<String> {
        if matches!(self.read(|v| v.telegram.clone()), TelegramUi::Starting) {
            return None;
        }
        self.telegram_epoch.fetch_add(1, Ordering::SeqCst); // an older request's wait ends
        self.change(|v| v.telegram = TelegramUi::Starting);
        match self.api.start_telegram_login(locale) {
            Ok(l) => {
                self.change(|v| v.telegram = TelegramUi::waiting(&l));
                self.spawn_telegram_wait();
                (l.flow == TelegramFlow::Code && crate::links::is_device_page(&l.verification_url)).then_some(l.verification_url)
            }
            Err(e) => {
                self.change(|v| v.telegram = TelegramUi::Failed { code: e.code });
                None
            }
        }
    }

    /// "Open the page again": the same request's page, for the shell to open. A newer page replaces the older browser.
    pub fn telegram_open_page(&self) -> Option<String> {
        if !matches!(self.read(|v| v.telegram.clone()), TelegramUi::Code { .. }) {
            return None;
        }
        let l = self.api.pending_telegram_login()?;
        (l.flow == TelegramFlow::Code && l.expires_at > unix_now() && crate::links::is_device_page(&l.verification_url)).then_some(l.verification_url)
    }

    /// Back on the screen or after a restart: the same request keeps going. Nothing is opened again by itself.
    pub fn telegram_resume(self: &Arc<Self>) {
        if self.read(|v| v.telegram.is_waiting()) {
            return;
        }
        let Some(l) = self.api.pending_telegram_login() else { return };
        self.change(|v| v.telegram = TelegramUi::waiting(&l));
        self.spawn_telegram_wait();
    }

    /// The epoch is taken here, before the thread runs, so a code typed right away already belongs to this wait.
    fn spawn_telegram_wait(self: &Arc<Self>) {
        let epoch = self.telegram_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.background(move |c| c.telegram_wait(epoch));
    }

    fn telegram_wait(&self, epoch: u64) {
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let _one = self.telegram_lock.lock().unwrap();
            if self.telegram_epoch.load(Ordering::SeqCst) != epoch {
                return;
            }
            match self.api.poll_telegram_login() {
                Ok(LoginProgress::Pending(p)) => {
                    self.telegram_offline(false);
                    self.telegram_progress(p.progress, p.attempts_left);
                }
                Ok(LoginProgress::Done) => {
                    self.telegram_epoch.fetch_add(1, Ordering::SeqCst);
                    self.change(|v| {
                        v.telegram = TelegramUi::Idle;
                        v.signed_in = true;
                    });
                    drop(_one);
                    self.sync_now();
                    return;
                }
                // Offline is not a failure of the request: keep waiting until it expires.
                Err(e) if e.code == "network" || e.status == 0 && e.code != "login_not_found" => {
                    let expired = self.api.pending_telegram_login().is_none_or(|l| l.expires_at <= unix_now());
                    if expired {
                        self.telegram_epoch.fetch_add(1, Ordering::SeqCst);
                        self.api.cancel_telegram_login();
                        self.change(|v| v.telegram = TelegramUi::Failed { code: "login_expired".into() });
                        return;
                    }
                    self.telegram_offline(true);
                }
                Err(e) => {
                    self.telegram_epoch.fetch_add(1, Ordering::SeqCst);
                    self.change(|v| v.telegram = TelegramUi::Failed { code: e.code });
                    return;
                }
            }
        }
    }

    fn telegram_offline(&self, now: bool) {
        if self.read(|v| matches!(v.telegram, TelegramUi::Code { offline, .. } if offline != now)) {
            self.change(|v| {
                if let TelegramUi::Code { offline, .. } = &mut v.telegram {
                    *offline = now;
                }
            });
        }
    }

    /// The live line of the code flow, from confirm's 202. Unchanged answers change nothing.
    fn telegram_progress(&self, progress: Option<String>, attempts: Option<u32>) {
        let differs = self.read(|v| match &v.telegram {
            TelegramUi::Code { progress: p, attempts_left: a, .. } => progress.as_ref().is_some_and(|x| x != p) || attempts.is_some() && attempts != *a,
            _ => false,
        });
        if differs {
            self.change(|v| {
                if let TelegramUi::Code { progress: p, attempts_left: a, .. } = &mut v.telegram {
                    if let Some(x) = progress {
                        *p = x;
                    }
                    if attempts.is_some() {
                        *a = attempts;
                    }
                }
            });
        }
    }

    /// The code from the bot typed in the app (fallback to the page). Wrong codes count against the same five
    /// attempts as on the page; the request goes on until it is signed in, burned, rejected or expired.
    pub fn telegram_code(self: &Arc<Self>, code: String) {
        if !matches!(self.read(|v| v.telegram.clone()), TelegramUi::Code { busy: false, .. }) {
            return;
        }
        let epoch = self.telegram_epoch.load(Ordering::SeqCst);
        let set = |c: &Controller, busy: bool, error: Option<String>, attempts: Option<u32>| {
            c.change(|v| {
                if let TelegramUi::Code { busy: b, error: e, attempts_left: a, .. } = &mut v.telegram {
                    *b = busy;
                    *e = error;
                    if attempts.is_some() {
                        *a = attempts;
                    }
                }
            });
        };
        set(self, true, None, None);
        self.background(move |c| {
            let one = c.telegram_lock.lock().unwrap();
            if c.telegram_epoch.load(Ordering::SeqCst) != epoch {
                return; // finished or cancelled meanwhile
            }
            match c.api.enter_telegram_code(&code) {
                Ok(CodeEntry::SignedIn) => {
                    c.telegram_epoch.fetch_add(1, Ordering::SeqCst);
                    c.change(|v| {
                        v.telegram = TelegramUi::Idle;
                        v.signed_in = true;
                    });
                    drop(one);
                    c.sync_now();
                }
                // Cancelled (or a new request) while this code was on its way: its answer belongs to nothing on screen.
                _ if c.telegram_epoch.load(Ordering::SeqCst) != epoch => {}
                Ok(CodeEntry::Approved) => set(&c, false, None, None),
                Ok(CodeEntry::Refused { code, attempts_left }) => set(&c, false, Some(code), attempts_left),
                Err(e) => {
                    c.telegram_epoch.fetch_add(1, Ordering::SeqCst);
                    c.change(|v| v.telegram = TelegramUi::Failed { code: e.code });
                }
            }
        });
    }

    pub fn telegram_cancel(&self) {
        self.telegram_epoch.fetch_add(1, Ordering::SeqCst);
        self.api.cancel_telegram_login();
        self.change(|v| v.telegram = TelegramUi::Idle);
    }

    // ---- email --------------------------------------------------------------------------------------

    pub fn email_send(self: &Arc<Self>, email: String, locale: String) {
        self.change(|v| v.email = EmailUi::Sending);
        self.background(move |c| {
            let next = match c.api.start_email_login(email.trim(), &locale) {
                Ok(()) => EmailUi::EnterCode { email: email.trim().to_string(), sent_at: unix_now(), busy: false, error: None },
                Err(e) => EmailUi::Failed { code: e.code },
            };
            c.change(|v| v.email = next);
        });
    }

    pub fn email_verify(self: &Arc<Self>, code: String) {
        let EmailUi::EnterCode { email, sent_at, busy: false, .. } = self.read(|v| v.email.clone()) else { return };
        self.change(|v| v.email = EmailUi::EnterCode { email: email.clone(), sent_at, busy: true, error: None });
        self.background(move |c| match c.api.verify_email_code(&email, code.trim()) {
            Ok(()) => {
                c.change(|v| {
                    v.email = EmailUi::EnterEmail;
                    v.signed_in = true;
                });
                c.sync_now();
            }
            Err(e) => c.change(|v| v.email = EmailUi::EnterCode { email, sent_at, busy: false, error: Some(e.code) }),
        });
    }

    /// One request per tap, at most once a minute; never repeated in the background.
    pub fn email_resend(self: &Arc<Self>, locale: String) {
        let EmailUi::EnterCode { email, sent_at, busy: false, .. } = self.read(|v| v.email.clone()) else { return };
        if unix_now() - sent_at < EMAIL_RESEND_SECS {
            return;
        }
        self.change(|v| v.email = EmailUi::EnterCode { email: email.clone(), sent_at, busy: true, error: None });
        self.background(move |c| {
            let next = match c.api.start_email_login(&email, &locale) {
                Ok(()) => EmailUi::EnterCode { email, sent_at: unix_now(), busy: false, error: None },
                Err(e) => EmailUi::EnterCode { email, sent_at, busy: false, error: Some(e.code) },
            };
            c.change(|v| v.email = next);
        });
    }

    pub fn email_reset(&self) {
        self.change(|v| v.email = EmailUi::EnterEmail);
    }

    // ---- payment ------------------------------------------------------------------------------------

    /// Returns the one-use link for the shell to open; it is not stored in the view or anywhere else.
    /// Nothing else is ever opened instead: on any error the user is told what to do.
    pub fn checkout_start(&self, plan: &str, action: &str, profile: Option<String>, language: &str, channel: Option<String>) -> Option<String> {
        if matches!(self.read(|v| v.checkout.clone()), CheckoutUi::Requesting) {
            return None;
        }
        // Only a plan this app is showing from the catalog: never the previous plan, never a Pro code without its descriptor.
        if !self.read(|v| v.catalog.iter().any(|p| p.code == plan)) {
            let action = action.to_string();
            self.change(|v| v.checkout = CheckoutUi::Failed { problem: "generic".into(), action, source: None, has_profiles: false });
            return None;
        }
        self.change(|v| v.checkout = CheckoutUi::Requesting);
        let locale = checkout::api_locale(language);
        let (source, has_profiles) = self.read(|v| {
            let a = v.account.as_ref();
            let profiles = v.subscription.as_ref().map_or(0, |s| s.profiles.len());
            let source = profile.as_ref().or(v.subscription.as_ref().and_then(|s| s.effective_id.as_ref())).and_then(|id| {
                a.and_then(|x| x.vpn_sources.iter().find(|(i, _)| i == id).map(|(_, s)| s.clone()))
            });
            (source, profiles > 0)
        });
        self.inner.lock().unwrap().last_request = Some((plan.to_string(), action.to_string(), profile.clone(), language.to_string()));
        match self.api.create_checkout_intent(plan, action, profile.as_deref(), locale, channel.as_deref()) {
            Ok(i) => {
                let pid = profile.unwrap_or_default();
                self.change(|v| v.checkout = CheckoutUi::Opened { channel: i.channel.clone(), profile_id: pid, operation_id: i.id.clone(), order: "awaiting_checkout".into(), checking: false });
                Some(i.url)
            }
            Err(e) => {
                if e.code == "app_update_required" {
                    self.refresh_catalog();
                }
                let problem = checkout::problem(&e.code, e.status).to_string();
                let action = action.to_string();
                self.change(|v| v.checkout = CheckoutUi::Failed { problem, action, source, has_profiles });
                None
            }
        }
    }

    /// The result is read from the App API only. Returning from a browser proves nothing.
    fn check_payment(&self) {
        let CheckoutUi::Opened { channel, profile_id, operation_id, order, .. } = self.read(|v| v.checkout.clone()) else { return };
        match self.api.checkout_status(Some(&operation_id)) {
            Ok(Some(r)) if r.state == "paid" => {
                let _ = (&channel, &profile_id);
                self.change(|v| v.checkout = CheckoutUi::Confirmed);
            }
            Ok(Some(r)) if r.state != order => {
                self.change(|v| {
                    if let CheckoutUi::Opened { order, .. } = &mut v.checkout {
                        *order = r.state.clone();
                    }
                });
            }
            _ => {}
        }
    }

    pub fn checkout_check(self: &Arc<Self>) {
        self.change(|v| {
            if let CheckoutUi::Opened { checking, .. } = &mut v.checkout {
                *checking = true;
            }
        });
        self.background(|c| {
            c.sync_now();
            c.change(|v| {
                if let CheckoutUi::Opened { checking, .. } = &mut v.checkout {
                    *checking = false;
                }
            });
        });
    }

    pub fn checkout_reset(&self) {
        self.change(|v| v.checkout = CheckoutUi::Idle);
    }

    /// Same plan, new one-use link.
    pub fn checkout_retry(&self) -> Option<String> {
        let (plan, action, profile, language) = self.inner.lock().unwrap().last_request.clone()?;
        self.checkout_start(&plan, &action, profile, &language, None)
    }

    // ---- email link ---------------------------------------------------------------------------------

    pub fn email_link_start(&self, email: &str, locale: &str) -> Value {
        result_json(self.api.start_email_link(email, locale).map(|()| json!({})))
    }

    pub fn email_link_confirm(self: &Arc<Self>, email: &str, code: &str) -> Value {
        let r = self.api.confirm_email_link(email, code);
        if r.is_ok() {
            self.sync();
        }
        result_json(r.map(|_| json!({})))
    }

    pub fn email_unlink(self: &Arc<Self>, id: &str) -> Value {
        let r = self.api.unlink_email(id);
        if r.is_ok() {
            self.sync();
        }
        result_json(r.map(|()| json!({})))
    }

    // ---- preferences --------------------------------------------------------------------------------

    pub fn mark_welcome_seen(&self) {
        self.change(|v| v.prefs.welcome_seen = true);
        self.save_prefs();
    }

    pub fn set_theme(&self, theme: &str) {
        if !matches!(theme, "system" | "light" | "dark") {
            return;
        }
        self.change(|v| v.prefs.theme = theme.to_string());
        self.save_prefs();
    }

    pub fn set_language(&self, language: &str) {
        if !matches!(language, "system" | "ru" | "en" | "fa" | "zh-CN") {
            return;
        }
        self.change(|v| v.prefs.language = language.to_string());
        self.save_prefs();
    }
}

static FAILURES: AtomicU64 = AtomicU64::new(0);

fn result_json(r: Result<Value, ApiError>) -> Value {
    match r {
        Ok(v) => json!({"ok": true, "value": v}),
        Err(e) => json!({"ok": false, "code": e.code, "status": e.status}),
    }
}

#[cfg(test)]
mod version_tests {
    use super::versions_differ;
    use marz_engine::ipc::{Status, PROTOCOL};

    #[test]
    fn a_helper_of_another_version_is_a_damaged_install_on_windows() {
        assert!(!versions_differ(PROTOCOL, "0.1.6", "0.1.6", true));
        assert!(versions_differ(PROTOCOL, "0.1.5", "0.1.6", true));
        assert!(versions_differ(PROTOCOL, "", "0.1.6", true), "a helper older than the field");
        assert!(versions_differ(PROTOCOL + 1, "0.1.6", "0.1.6", true));
    }

    #[test]
    fn a_linux_package_may_keep_an_earlier_helper_of_the_same_protocol() {
        assert!(!versions_differ(PROTOCOL, "", "0.1.6", false));
        assert!(versions_differ(PROTOCOL - 1, "", "0.1.6", false));
    }

    #[test]
    fn the_status_of_an_older_helper_still_parses() {
        let old = r#"{"protocol":4,"state":"stopped","wanted":false,"selected":null,"active":null,"error":null,"restarts":0,"kill_switch":"off","needs_request":false,"session":"none"}"#;
        let s: Status = serde_json::from_str(old).unwrap();
        assert_eq!(s.version, "");
    }
}

#[cfg(all(test, unix))]
mod quit_tests {
    use super::*;
    use crate::http::Endpoint;
    use crate::vault::{FixedKey, Vault};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    /// Stands in for the service: answers by the script, records what it was asked. Only logic: no network, no firewall.
    pub(super) struct FakeHelper {
        pub(super) socket: std::path::PathBuf,
        asked: Arc<Mutex<Vec<String>>>,
    }

    pub(super) fn status(state: &str, wanted: bool, armed: bool, session: &str, error: Option<&str>, needs_request: bool) -> Value {
        json!({"protocol": PROTOCOL, "version": "t", "state": state, "wanted": wanted, "selected": null, "active": null, "error": error,
               "restarts": 0, "kill_switch": if armed {"armed"} else {"off"}, "needs_request": needs_request, "session": session})
    }

    pub(super) fn on(session: &str) -> Value {
        status("running", true, true, session, None, false)
    }

    pub(super) fn off() -> Value {
        status("stopped", false, false, "none", None, false)
    }

    /// `answer` gets the command and how many Stops came so far. None: the request hangs with no reply.
    pub(super) fn fake(dir: &std::path::Path, answer: impl Fn(&str, usize) -> Option<Value> + Send + 'static) -> FakeHelper {
        let socket = dir.join("h.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            let mut stops = 0;
            for stream in listener.incoming().flatten() {
                let mut line = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let cmd = serde_json::from_str::<Value>(&line).ok().and_then(|v| v["cmd"].as_str().map(str::to_string)).unwrap_or_default();
                if cmd == "stop" {
                    stops += 1;
                }
                log.lock().unwrap().push(cmd.clone());
                match answer(&cmd, stops) {
                    Some(v) => {
                        let mut reply = v;
                        if reply.get("code").is_some() {
                            reply["result"] = json!("error");
                        } else {
                            reply["result"] = json!("status");
                        }
                        let _ = writeln!(&stream, "{reply}");
                    }
                    None => std::mem::forget(stream),
                }
            }
        });
        FakeHelper { socket, asked }
    }

    pub(super) fn controller(dir: &std::path::Path, socket: &std::path::Path) -> Arc<Controller> {
        let vault = Arc::new(Vault::open(dir, &FixedKey([9; 32])));
        let api = AppApi::new(Endpoint::parse("https://127.0.0.1:1").unwrap(), vault);
        Controller::new(api, HelperClient::new(socket.to_str().unwrap()), dir, "t", true)
    }

    pub(super) fn temp() -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!("marz-quit-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn stops(h: &FakeHelper) -> usize {
        h.asked.lock().unwrap().iter().filter(|c| *c == "stop").count()
    }

    #[test]
    fn vpn_on_asks_first_and_changes_nothing() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(c.view().quit, QuitUi::Confirm);
        assert_eq!(stops(&h), 0);
        assert_eq!(c.unless_quitting(|| 1), Some(1), "the VPN goes on working while the question is open");
    }

    #[test]
    fn vpn_connecting_asks_first() {
        let d = temp();
        let h = fake(&d, |_, _| Some(status("starting", true, false, "mine", None, false)));
        let c = controller(&d, &h.socket);
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(c.view().quit, QuitUi::Confirm);
    }

    #[test]
    fn a_block_left_with_no_tunnel_is_not_closed_past() {
        let d = temp();
        // The view still says off, as before the first answer: only the service's word counts.
        let h = fake(&d, |_, _| Some(status("starting", true, true, "mine", None, true)));
        let c = controller(&d, &h.socket);
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(c.view().quit, QuitUi::Confirm);
    }

    #[test]
    fn a_block_that_failed_to_come_down_asks_again() {
        let d = temp();
        let h = fake(&d, |_, _| Some(status("starting", true, true, "mine", Some("killswitch_remove_failed"), false)));
        let c = controller(&d, &h.socket);
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(c.view().quit, QuitUi::Confirm);
    }

    #[test]
    fn vpn_off_closes_with_no_question() {
        let d = temp();
        let h = fake(&d, |_, _| Some(off()));
        let c = controller(&d, &h.socket);
        assert_eq!(c.begin_quit(), QuitStart::Close);
        assert_eq!(stops(&h), 0);
        assert_eq!(c.unless_quitting(|| 1), None, "nothing can start on the way out");
    }

    #[test]
    fn another_users_session_closes_with_no_question() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("other")));
        let c = controller(&d, &h.socket);
        assert_eq!(c.begin_quit(), QuitStart::Close);
        assert_eq!(stops(&h), 0);
    }

    #[test]
    fn cancel_touches_nothing_and_the_next_quit_asks_again() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        c.begin_quit();
        c.quit_cancel();
        assert_eq!(c.view().quit, QuitUi::Idle);
        assert_eq!(stops(&h), 0);
        assert_eq!(c.view().engine, "connected");
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(c.view().quit, QuitUi::Confirm);
    }

    #[test]
    fn a_second_quit_while_the_question_is_open_only_shows_it() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        c.begin_quit();
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(stops(&h), 0);
    }

    #[test]
    fn yes_stops_the_vpn_and_closes_only_when_confirmed() {
        let d = temp();
        let h = fake(&d, |_, stops| Some(if stops == 0 { on("mine") } else { off() }));
        let c = controller(&d, &h.socket);
        c.begin_quit();
        assert!(c.quit_waits_for_user());
        assert_eq!(c.disconnect_for_quit(), Some(Ok(())));
        assert_eq!(stops(&h), 1);
    }

    #[test]
    fn failure_after_yes_shows_the_error_and_retry_finishes() {
        let d = temp();
        let h = fake(&d, |_, stops| {
            Some(match stops {
                0 => on("mine"),
                1 => status("starting", true, true, "mine", Some("killswitch_remove_failed"), false),
                _ => off(),
            })
        });
        let c = controller(&d, &h.socket);
        c.begin_quit();
        assert_eq!(c.disconnect_for_quit(), Some(Err("killswitch_remove_failed".into())));
        assert_eq!(c.view().quit, QuitUi::Failed { code: "killswitch_remove_failed".into() });
        assert!(c.quit_waits_for_user());
        assert_eq!(c.disconnect_for_quit(), Some(Ok(())));
        assert_eq!(stops(&h), 2);
    }

    #[test]
    fn a_service_that_cannot_answer_is_an_error_not_a_close() {
        let d = temp();
        let c = controller(&d, &d.join("nothing.sock"));
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(c.view().quit, QuitUi::Failed { code: "helper_unreachable".into() });
    }

    #[test]
    fn quit_during_the_error_only_shows_it_and_never_closes() {
        let d = temp();
        let c = controller(&d, &d.join("nothing.sock"));
        c.begin_quit();
        assert_eq!(c.begin_quit(), QuitStart::Show);
        assert_eq!(c.view().quit, QuitUi::Failed { code: "helper_unreachable".into() });
    }

    #[test]
    fn a_click_with_no_question_on_screen_is_not_allowed() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        assert!(!c.quit_waits_for_user());
    }

    #[test]
    fn vpn_on_quit_stops_it_and_waits_for_the_network() {
        let d = temp();
        // Stop is taken at once, and the service needs a few more answers until the block is down.
        let seen = Arc::new(AtomicU64::new(0));
        let n = seen.clone();
        let h = fake(&d, move |_, stops| {
            if stops == 0 {
                return Some(on("mine"));
            }
            match n.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => Some(status("stopping", true, true, "mine", None, false)),
                _ => Some(off()),
            }
        });
        let c = controller(&d, &h.socket);
        assert_eq!(c.disconnect_for_quit(), Some(Ok(())));
        assert_eq!(stops(&h), 1, "the big button's one Stop");
        assert!(seen.load(Ordering::SeqCst) >= 3, "did not leave before the service said Stopped");
    }

    #[test]
    fn vpn_off_quit_closes_without_a_stop() {
        let d = temp();
        let h = fake(&d, |_, _| Some(off()));
        let c = controller(&d, &h.socket);
        assert_eq!(c.disconnect_for_quit(), Some(Ok(())));
        assert_eq!(stops(&h), 0);
    }

    #[test]
    fn another_users_session_is_left_alone() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("other")));
        let c = controller(&d, &h.socket);
        assert_eq!(c.disconnect_for_quit(), Some(Ok(())));
        assert_eq!(stops(&h), 0);
    }

    #[test]
    fn block_that_cannot_be_removed_keeps_the_app_open() {
        let d = temp();
        let h = fake(&d, |_, stops| Some(if stops == 0 { on("mine") } else { status("starting", true, true, "mine", Some("killswitch_remove_failed"), false) }));
        let c = controller(&d, &h.socket);
        assert_eq!(c.disconnect_for_quit(), Some(Err("killswitch_remove_failed".into())));
        assert_eq!(c.view().quit, QuitUi::Failed { code: "killswitch_remove_failed".into() });
        assert!(c.quit_waits_for_user());
    }

    #[test]
    fn retry_after_a_failed_removal_sends_stop_again() {
        let d = temp();
        // The old error stays in the status until a new Stop clears it, and this time the removal works.
        let h = fake(&d, |_, stops| Some(if stops == 0 { status("starting", true, true, "mine", Some("killswitch_remove_failed"), false) } else { off() }));
        let c = controller(&d, &h.socket);
        assert_eq!(c.disconnect_for_quit(), Some(Ok(())));
        assert_eq!(stops(&h), 1);
    }

    #[test]
    fn refused_stop_keeps_the_app_open() {
        let d = temp();
        let h = fake(&d, |cmd, _| Some(if cmd == "stop" { json!({"code": "engine_refused"}) } else { on("mine") }));
        let c = controller(&d, &h.socket);
        assert_eq!(c.disconnect_for_quit(), Some(Err("engine_refused".into())));
    }

    #[test]
    fn missing_service_keeps_the_app_open_and_a_retry_works_when_it_returns() {
        let d = temp();
        let socket = d.join("h.sock");
        let c = controller(&d, &socket);
        assert_eq!(c.disconnect_for_quit_within(Duration::from_millis(1200)), Some(Err("helper_unreachable".into())));
        assert!(c.quit_waits_for_user());
        let h = fake(&d, |_, _| Some(off()));
        assert_eq!(c.disconnect_for_quit(), Some(Ok(())));
        assert_eq!(stops(&h), 0);
    }

    #[test]
    fn service_that_returns_mid_quit_gets_the_stop_again() {
        let d = temp();
        let socket = d.join("h.sock");
        let c = controller(&d, &socket);
        let waiter = c.clone();
        let quit = std::thread::spawn(move || waiter.disconnect_for_quit());
        std::thread::sleep(Duration::from_millis(600));
        let h = fake(&d, |_, stops| Some(if stops == 0 { on("mine") } else { off() }));
        assert_eq!(quit.join().unwrap(), Some(Ok(())));
        assert_eq!(stops(&h), 1);
    }

    #[test]
    fn hung_service_cannot_hold_the_app_past_the_limit() {
        let d = temp();
        let h = fake(&d, |_, _| None);
        let c = controller(&d, &h.socket);
        let begun = Instant::now();
        assert_eq!(c.disconnect_for_quit_within(Duration::from_millis(800)), Some(Err("quit_timeout".into())));
        assert!(begun.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn service_that_never_finishes_is_reported() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        assert_eq!(c.disconnect_for_quit_within(Duration::from_millis(800)), Some(Err("quit_timeout".into())));
        assert_eq!(stops(&h), 1, "one Stop, then waiting");
    }

    #[test]
    fn a_second_quit_during_the_first_does_nothing() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        let first = c.clone();
        let running = std::thread::spawn(move || first.disconnect_for_quit_within(Duration::from_millis(1000)));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(c.disconnect_for_quit(), None);
        assert!(running.join().unwrap().is_some());
        assert_eq!(stops(&h), 1);
    }

    #[test]
    fn nothing_can_turn_the_tunnel_back_on_during_quit() {
        let d = temp();
        // Status keeps asking for credentials, as a helper restarted with the block up does.
        let h = fake(&d, |_, stops| Some(if stops == 0 { status("starting", true, true, "mine", None, true) } else { status("stopping", true, true, "mine", None, true) }));
        let c = controller(&d, &h.socket);
        let request = EngineRequest { routes: vec![], selected: AUTO_TAG.to_string() };
        assert!(c.store_request(Some(&request)));
        let _ = c.disconnect_for_quit_within(Duration::from_millis(600));
        c.poll_helper();
        c.change(|v| v.engine = "disconnected".into());
        c.toggle();
        assert_eq!(h.asked.lock().unwrap().iter().filter(|x| *x == "start" || *x == "replace").count(), 0);
    }

    #[test]
    fn back_to_the_app_opens_the_way_again() {
        let d = temp();
        let h = fake(&d, |_, stops| Some(if stops == 0 { on("mine") } else { status("starting", true, true, "mine", Some("killswitch_remove_failed"), false) }));
        let c = controller(&d, &h.socket);
        let _ = c.disconnect_for_quit();
        c.quit_cancel();
        assert_eq!(c.view().quit, QuitUi::Idle);
        assert!(!c.quit_waits_for_user());
        assert_eq!(c.unless_quitting(|| 1), Some(1));
    }

    #[test]
    fn cancel_cannot_interrupt_a_quit_in_progress() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        let first = c.clone();
        let running = std::thread::spawn(move || first.disconnect_for_quit_within(Duration::from_millis(800)));
        std::thread::sleep(Duration::from_millis(200));
        c.quit_cancel();
        assert_eq!(c.view().quit, QuitUi::Disconnecting);
        assert_eq!(c.unless_quitting(|| 1), None);
        let _ = running.join();
    }

    #[test]
    fn a_new_start_of_the_app_reads_the_real_state() {
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        c.poll_helper();
        let v = c.view();
        assert_eq!((v.engine.as_str(), v.wanted, v.kill_switch.as_str()), ("connected", true, "armed"));
        assert_eq!(stops(&h), 0, "opening the app changes nothing");
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;
    use crate::vault::{FixedKey, Vault};
    use std::sync::atomic::AtomicUsize;

    const NOW: i64 = 1_800_000_000;

    fn manifest(linux: &str, windows: &str) -> Vec<u8> {
        json!({"schema": 1, "platforms": {"android": {"channel": "stable", "version": "1.0.1", "version_code": 1000092}, "linux": {"channel": "stable", "version": linux}, "windows": {"channel": "beta", "version": windows}}}).to_string().into_bytes()
    }

    fn make(version: &str) -> (Arc<Controller>, std::path::PathBuf) {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("marz-update-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&dir).unwrap();
        (open(&dir, version), dir)
    }

    fn open(dir: &std::path::Path, version: &str) -> Arc<Controller> {
        let vault = Arc::new(Vault::open(dir, &FixedKey([7; 32])));
        let api = AppApi::new(Endpoint::parse("https://example.invalid").unwrap(), vault);
        // Nothing listens here: a check that touched the service would fail these tests by waiting, and the tests assert it never does.
        Controller::new(api, HelperClient::new(dir.join("no-service").to_str().unwrap()), dir, version, true)
    }

    /// The current version and the published one, on whichever platform runs the test.
    fn answer(body: Vec<u8>, calls: Arc<AtomicUsize>) -> UpdateSource {
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(body.clone())
        })
    }

    #[test]
    fn three_results_of_the_button() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (c, _d) = make("0.1.2-6");
        c.set_update_source(answer(manifest("0.1.2-6", "0.1.2-6"), calls.clone()));
        c.run_update_check(true, NOW);
        assert_eq!(c.view().update, UpdateUi::Latest);
        c.set_update_source(answer(manifest("0.1.2-7", "0.1.2-7"), calls.clone()));
        c.run_update_check(true, NOW);
        assert_eq!(c.view().update, UpdateUi::Available { version: "0.1.2-7".into() });
        c.set_update_source(Arc::new(|| Err(())));
        c.run_update_check(true, NOW);
        assert_eq!(c.view().update, UpdateUi::Failed);
        c.set_update_source(answer(b"<html>a captive page</html>".to_vec(), calls));
        c.run_update_check(true, NOW);
        assert_eq!(c.view().update, UpdateUi::Failed, "a page that is not the manifest is a failed check");
    }

    #[test]
    fn automatic_check_at_most_once_in_24_hours_and_kept_across_restarts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (c, d) = make("0.1.2-6");
        c.set_update_source(answer(manifest("0.1.2-7", "0.1.2-7"), calls.clone()));
        c.auto_update_check(NOW);
        c.auto_update_check(NOW + 60);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(c);
        let again = open(&d, "0.1.2-6");
        again.set_update_source(answer(manifest("0.1.2-8", "0.1.2-8"), calls.clone()));
        assert_eq!(again.view().update, UpdateUi::Available { version: "0.1.2-7".into() }, "what was found stays on show");
        again.auto_update_check(NOW + 3600);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a restart within 24 hours does not check");
        again.auto_update_check(NOW + updates::EVERY_SECS);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(again.view().update, UpdateUi::Available { version: "0.1.2-8".into() });
    }

    #[test]
    fn a_failed_automatic_check_stays_quiet_and_counts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (c, _d) = make("0.1.2-6");
        let counted = calls.clone();
        c.set_update_source(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(())
        }));
        c.auto_update_check(NOW);
        assert_eq!(c.view().update, UpdateUi::Idle);
        c.auto_update_check(NOW + 60);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn after_the_update_the_old_notice_is_gone() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (c, d) = make("0.1.2-6");
        c.set_update_source(answer(manifest("0.1.2-7", "0.1.2-7"), calls));
        c.run_update_check(true, NOW);
        drop(c);
        assert_eq!(open(&d, "0.1.2-7").view().update, UpdateUi::Idle);
        assert_eq!(open(&d, "0.1.2-8").view().update, UpdateUi::Idle);
    }

    #[test]
    fn an_older_published_version_is_not_an_update() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (c, _d) = make("0.1.2-7");
        c.set_update_source(answer(manifest("0.1.2-6", "0.1.2-6"), calls));
        c.run_update_check(true, NOW);
        assert_eq!(c.view().update, UpdateUi::Latest);
    }

    #[test]
    fn the_check_leaves_the_vpn_state_alone() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (c, _d) = make("0.1.2-6");
        let (engine, wanted, ks, session) = c.read(|v| (v.engine.clone(), v.wanted, v.kill_switch.clone(), v.session.clone()));
        c.set_update_source(answer(manifest("0.1.2-7", "0.1.2-7"), calls));
        c.run_update_check(true, NOW);
        assert_eq!(c.read(|v| (v.engine.clone(), v.wanted, v.kill_switch.clone(), v.session.clone())), (engine, wanted, ks, session));
    }

    #[test]
    fn prefs_of_the_published_version_still_read() {
        let (c, d) = make("0.1.2-6");
        drop(c);
        std::fs::write(d.join("prefs.json"), r#"{"theme":"dark","language":"ru","kill_switch":false}"#).unwrap();
        let v = open(&d, "0.1.2-6").view();
        assert_eq!((v.prefs.theme.as_str(), v.prefs.kill_switch, v.prefs.update_checked_at, v.prefs.update_latest), ("dark", false, 0, None));
    }

    fn catalog_answer(pro: bool) -> Value {
        let mut c = json!({"plans": [{"code": "basic", "period_days": 30, "quota_bytes": 107374182400u64, "price_usd": "2.00"}, {"code": "unlimited", "period_days": 30, "quota_bytes": null, "price_usd": "4.00"}, {"code": "unlimited_6m", "period_days": 180, "quota_bytes": null, "price_usd": "20.00"}]});
        if pro {
            for (i, n) in [(1, 1), (2, 6)] {
                c["plans"][i]["product"] = json!("pro");
                c["plans"][i]["pro"] = json!({"full_speed_bytes": 300000000000u64, "package_days": 30, "packages": n, "after_full_speed_bps": 2000000, "speed_limit_scope": "account", "data_cap": null});
            }
        }
        c
    }

    fn codes(c: &Controller) -> (Vec<String>, String) {
        let v = c.view();
        (v.catalog.iter().map(|p| p.code.clone()).collect(), v.catalog_source)
    }

    #[test]
    fn plans_come_from_the_catalog_then_the_cache_then_basic_only() {
        let (c, d) = make("t");
        assert_eq!(codes(&c), (vec!["basic".to_string()], "builtin".to_string()), "nothing read yet: Basic only, no Pro");
        c.set_catalog_source(Arc::new(|| Err(())));
        c.refresh_catalog();
        assert_eq!(codes(&c).0, ["basic"]);
        c.set_catalog_source(Arc::new(|| Ok(catalog_answer(false))));
        c.refresh_catalog();
        assert_eq!(codes(&c), (vec!["basic".to_string()], "server".to_string()), "Pro off: the previous plan is never offered");
        c.set_catalog_source(Arc::new(|| Ok(catalog_answer(true))));
        c.refresh_catalog();
        assert_eq!(codes(&c).0, ["basic", "unlimited", "unlimited_6m"]);
        // Unreachable or nonsense: what was shown stays.
        c.set_catalog_source(Arc::new(|| Err(())));
        c.refresh_catalog();
        c.set_catalog_source(Arc::new(|| Ok(json!({"plans": []}))));
        c.refresh_catalog();
        assert_eq!(codes(&c).0, ["basic", "unlimited", "unlimited_6m"]);
        // Next start, offline: the last valid catalog.
        let again = open(&d, "t");
        assert_eq!(codes(&again), (vec!["basic".to_string(), "unlimited".to_string(), "unlimited_6m".to_string()], "cached".to_string()));
        again.set_catalog_source(Arc::new(|| Ok(catalog_answer(false))));
        again.refresh_catalog();
        assert_eq!(codes(&open(&d, "t")), (vec!["basic".to_string()], "cached".to_string()), "Pro switched off again: the cache follows");
    }

    #[test]
    fn checkout_only_for_a_plan_on_show() {
        let (c, _d) = make("t");
        assert_eq!(c.checkout_start("unlimited", "buy", None, "en", None), None);
        assert!(matches!(c.view().checkout, CheckoutUi::Failed { ref problem, .. } if problem == "generic"), "{:?}", c.view().checkout);
        c.checkout_reset();
        c.set_catalog_source(Arc::new(|| Ok(catalog_answer(false))));
        c.refresh_catalog();
        assert_eq!(c.checkout_start("unlimited_6m", "buy", None, "en", None), None);
        assert!(matches!(c.view().checkout, CheckoutUi::Failed { ref problem, .. } if problem == "generic"));
    }
}

#[cfg(test)]
mod telegram_code_tests {
    use super::*;
    use crate::vault::{FixedKey, Vault};
    use std::sync::atomic::AtomicUsize;

    const CLAIM: &str = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-AbCd";

    /// A controller whose App API refuses every connection at once (nothing listens on port 1).
    fn make(record: Option<Value>) -> (Arc<Controller>, Arc<Vault>) {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("marz-tgcode-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vault = Arc::new(Vault::open(&dir, &FixedKey([7; 32])));
        if let Some(r) = record {
            assert!(vault.put(vault::PENDING_TELEGRAM, Some(r)));
        }
        let config = crate::tls::client_config_with(rustls::RootCertStore::empty()).unwrap();
        let api = AppApi::new(Endpoint::parse_with("https://127.0.0.1:1", config).unwrap(), vault.clone());
        (Controller::new(api, HelperClient::new(dir.join("no-service").to_str().unwrap()), &dir, "test", true), vault)
    }

    fn code_record(url: &str) -> Value {
        json!({"flow": "code", "login_id": "L".repeat(32), "verifier": "v".repeat(64), "expires_at": unix_now() + 600,
               "telegram_url": "https://t.me/MarzReality_bot?start=login_K7QP9M2X", "match_code": "", "ref": "K7QP-9M2X", "verification_url": url})
    }

    fn page() -> String {
        format!("https://marzvpn.com/ru/device/#c={CLAIM}")
    }

    fn wait(c: &Controller, f: impl Fn(&TelegramUi) -> bool) -> bool {
        for _ in 0..100 {
            if f(&c.view().telegram) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn after_a_restart_the_code_request_is_shown_again_and_the_page_is_not_reopened_by_itself() {
        let (c, _) = make(Some(code_record(&page())));
        c.telegram_resume();
        match c.view().telegram {
            TelegramUi::Code { reference, progress, can_open_page, busy, error, .. } => {
                assert_eq!((reference.as_str(), progress.as_str(), can_open_page, busy, error), ("K7QP-9M2X", "waiting", true, false, None));
            }
            other => panic!("{other:?}"),
        }
        // Only the button hands the page to the shell; the view never carries it, nor its secret.
        assert_eq!(c.telegram_open_page().as_deref(), Some(page().as_str()));
        let shown = c.view_json().to_string();
        assert!(!shown.contains(CLAIM) && !shown.contains("verification_url") && !shown.contains("/device/"), "{shown}");
        assert!(shown.contains(r#""state":"code""#) && shown.contains(r#""ref":"K7QP-9M2X""#), "{shown}");
        c.telegram_cancel();
    }

    #[test]
    fn a_page_link_of_any_other_shape_is_never_opened() {
        for bad in ["https://evil.example/device/#c=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789", "https://marzvpn.com/account/", "http://marzvpn.com/device/#c=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"] {
            let (c, _) = make(Some(code_record(bad)));
            c.telegram_resume();
            assert!(matches!(c.view().telegram, TelegramUi::Code { can_open_page: false, .. }), "{bad}");
            assert_eq!(c.telegram_open_page(), None, "{bad}");
            c.telegram_cancel();
        }
    }

    #[test]
    fn a_classic_request_saved_by_an_older_build_resumes_as_number_matching() {
        let old = json!({"login_id": "abc", "verifier": "v", "expires_at": unix_now() + 200, "telegram_url": "https://t.me/MarzReality_bot?start=applogin_abc", "match_code": "47"});
        let (c, _) = make(Some(old));
        c.telegram_resume();
        assert!(matches!(c.view().telegram, TelegramUi::Waiting { ref match_code, .. } if match_code == "47"));
        assert_eq!(c.telegram_open_page(), None, "no page in the classic flow");
        c.telegram_cancel();
    }

    #[test]
    fn a_code_typed_while_offline_is_refused_and_the_request_stays() {
        let (c, vault) = make(Some(code_record(&page())));
        c.telegram_resume();
        c.telegram_code("123 456".into());
        assert!(wait(&c, |t| matches!(t, TelegramUi::Code { busy: false, error: Some(e), .. } if e == "network")), "{:?}", c.view().telegram);
        assert!(wait(&c, |t| matches!(t, TelegramUi::Code { offline: true, .. })), "the poll says it is offline and keeps waiting");
        assert!(vault.get(vault::PENDING_TELEGRAM).is_some());
        c.telegram_code("12".into());
        assert!(wait(&c, |t| matches!(t, TelegramUi::Code { busy: false, error: Some(e), .. } if e == "invalid_code_format")));
        c.telegram_cancel();
        assert!(matches!(c.view().telegram, TelegramUi::Idle));
        assert!(vault.get(vault::PENDING_TELEGRAM).is_none());
        assert_eq!(c.telegram_open_page(), None);
    }

    #[test]
    fn a_failed_start_opens_nothing() {
        let (c, _) = make(None);
        assert_eq!(c.telegram_start("ru"), None);
        assert!(matches!(c.view().telegram, TelegramUi::Failed { ref code } if code == "network"));
    }

    #[test]
    fn an_expired_request_ends_while_offline() {
        let mut r = code_record(&page());
        r["expires_at"] = json!(unix_now() - 1);
        let (c, vault) = make(Some(r));
        c.telegram_resume();
        assert!(wait(&c, |t| matches!(t, TelegramUi::Failed { code } if code == "login_expired")), "{:?}", c.view().telegram);
        assert!(vault.get(vault::PENDING_TELEGRAM).is_none());
    }
}

#[cfg(all(test, unix))]
mod traffic_tests {
    use super::quit_tests::{controller, fake, off, on, temp};
    use super::*;

    /// What the home screen says about a failed check. Pure state: `apply_check` is given the verdict, no
    /// socket is opened. A full DNS outage must not be shown as lost traffic, and neither may be blamed
    /// when the computer has no network or the tunnel is not running.
    #[test]
    fn a_full_dns_outage_is_told_from_lost_traffic_and_from_no_network() {
        FAILURES.store(0, Ordering::SeqCst);
        let d = temp();
        let h = fake(&d, |_, _| Some(on("mine")));
        let c = controller(&d, &h.socket);
        c.poll_helper();
        assert_eq!(c.view().engine, "connected");
        let epoch = c.check_epoch.load(Ordering::SeqCst);

        // One failure only hides the delay: nothing is claimed to the user yet.
        c.apply_check(epoch, CheckResult::Failed { dns: true }, true);
        assert_eq!(c.view().traffic, "unknown");

        // No name resolves although the computer is online: that is DNS, not the tunnel.
        c.apply_check(epoch, CheckResult::Failed { dns: true }, true);
        assert_eq!(c.view().traffic, "dns");

        // The first successful check takes the warning away by itself.
        c.apply_check(epoch, CheckResult::Ok(Some(12)), true);
        assert_eq!((c.view().traffic.as_str(), c.view().live_ms), ("ok", Some(12)));

        // Names resolve and connections still fail: traffic is lost, DNS is not blamed.
        c.apply_check(epoch, CheckResult::Failed { dns: false }, true);
        c.apply_check(epoch, CheckResult::Failed { dns: false }, true);
        assert_eq!(c.view().traffic, "lost");

        // Nothing is online: a failed resolve says nothing about the DNS servers.
        c.apply_check(epoch, CheckResult::Failed { dns: true }, false);
        c.apply_check(epoch, CheckResult::Failed { dns: true }, false);
        assert_eq!(c.view().traffic, "no_network");

        // A tunnel that is not running belongs to the service, not to a check: nothing is written.
        let d2 = temp();
        let h2 = fake(&d2, |_, _| Some(off()));
        let c2 = controller(&d2, &h2.socket);
        c2.poll_helper();
        assert_eq!(c2.view().engine, "disconnected");
        let epoch2 = c2.check_epoch.load(Ordering::SeqCst);
        c2.apply_check(epoch2, CheckResult::Failed { dns: true }, true);
        c2.apply_check(epoch2, CheckResult::Failed { dns: true }, true);
        assert_eq!(c2.view().traffic, "unknown", "a failed check never reports DNS while the VPN is off");
    }
}
