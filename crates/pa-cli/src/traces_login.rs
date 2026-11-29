//! The Prime Agent Traces login (TS `runPrimeAgentTracesLogin`): the
//! prime-cli credential reuse, the RSA browser challenge raced against
//! the paste prompt, the access check, and the credential write — all
//! through the inline auth panel.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};

use pa_core::agent_traces::resolve_traces_base_url;
use pa_core::auth::{
    AuthCredential,
    AuthStorage,
    DEFAULT_REQUEST_TIMEOUT_MS,
    PRIME_AGENT_TRACES_PROVIDER_ID,
    PRIME_AGENT_TRACES_PROVIDER_NAME,
    PrimeAccessError,
    PrimeAgentTracesCallbacks,
    PrimeAgentTracesLoginOptions,
    PrimeAuthInfo,
    ReqwestPrimeHttp,
    check_prime_agent_traces_access,
    login_prime_agent_traces,
};
use pa_tui::auth_panel::{PastePromptTone, PasteStyle};
use pa_tui::traces::TraceLoginOutcome;

/// The armed prompt after the browser URL shows.
const BROWSER_PROMPT: &str =
    "Complete the sign-in in your browser, or paste a Prime API key below:";
/// TS the browser-unavailable fallback's prompt.
const FALLBACK_PROMPT: &str = "Paste a Prime API key below:";

/// The login's terminal surface: the progress lines, the auth URL (with the browser
/// open), and the paste prompt
/// (`Send + Sync` for the race's boxed arms).
pub(crate) trait TracesLoginUi: Send + Sync {
    fn progress(&self, message: &str);
    /// The driving surface's cooperative cancel state: the flow checks it
    /// before its credential writes, so a cancelled flow cannot authenticate.
    fn is_cancelled(&self) -> bool {
        false
    }
    /// The auth URL (with the browser open).
    fn on_auth(&self, url: &str, instructions: &str);
    /// One paste prompt: an empty line re-reads, `None` (the input surface went away) cancels the
    /// login.
    fn prompt_line(
        &self,
        prompt: &str,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>>;
}

/// The login's resolved inputs; the prime-cli reuse candidate is enabled only when the agent dir is
/// the resolved default.
pub(crate) struct TracesLoginInputs<'a> {
    pub agent_dir: &'a Path,
    pub http: &'a dyn pa_core::auth::PrimeHttp,
    pub prime_cli_config_path: Option<&'a Path>,
}

/// The whole flow against the inline auth panel; no surface touches the terminal.
pub(crate) async fn run_traces_login(
    agent_dir: &Path,
    panel: pa_tui::auth_panel::AuthPanelHandle,
) -> TraceLoginOutcome {
    let http = ReqwestPrimeHttp;
    let prime_cli_config_path: Option<PathBuf> = (agent_dir == crate::config::get_agent_dir())
        .then(pa_core::auth::default_prime_cli_config_path);
    let inputs = TracesLoginInputs {
        agent_dir,
        http: &http,
        prime_cli_config_path: prime_cli_config_path.as_deref(),
    };
    run_traces_login_inner(&inputs, &PanelTracesLoginUi::new(panel)).await
}

async fn run_traces_login_inner(
    inputs: &TracesLoginInputs<'_>,
    ui: &dyn TracesLoginUi,
) -> TraceLoginOutcome {
    let options = PrimeAgentTracesLoginOptions::new(inputs.prime_cli_config_path);
    // The paste prompt arms when the browser URL shows, and again under the
    // fallback text when the browser flow fails.
    let (arm_tx, mut arm_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let on_auth = {
        let armed = armed.clone();
        let arm_tx = arm_tx.clone();
        move |info: &PrimeAuthInfo| {
            ui.on_auth(&info.url, &info.instructions);
            if !armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let _ = arm_tx.send(BROWSER_PROMPT.to_string());
            }
        }
    };
    let on_progress = |message: &str| ui.progress(message);
    let callbacks = PrimeAgentTracesCallbacks {
        on_auth: &on_auth,
        on_progress: Some(&on_progress),
    };
    let mut login = pin!(login_prime_agent_traces(inputs.http, &options, &callbacks));
    // The local sender keeps the arm channel open for the fallback arm (the login future's own
    // sender dies with it).
    let _keep_arm_open = arm_tx;

    let mut manual: Option<Pin<Box<dyn Future<Output = Option<String>> + Send + '_>>> = None;
    // Whether the arm signal has been consumed (the closure's armed flag
    // guards the double-send; this gates the select arm).
    let mut arm_seen = false;
    let mut login_dead = false;
    loop {
        // The race: whichever settles first wins; the loser is dropped (the
        // browser abort on a manual key, the paste read on a browser key).
        enum Step {
            Login(Result<(String, pa_core::auth::PrimeAgentTracesLoginSource), String>),
            Armed,
            Manual(Option<String>),
        }
        let step = tokio::select! {
            result = &mut login, if !login_dead => Step::Login(result),
            _ = arm_rx.recv(), if !arm_seen => Step::Armed,
            line = async { manual.as_mut().expect("the manual read is armed").as_mut().await }, if manual.is_some() => Step::Manual(line),
        };
        match step {
            Step::Login(Ok((api_key, _source))) => {
                // A cancelled surface never authenticates (the check before the credential write).
                if ui.is_cancelled() {
                    return TraceLoginOutcome::Cancelled;
                }
                return complete_login(inputs, &api_key);
            }
            Step::Login(Err(error)) => {
                // The browser-unavailable fallback: fall back to plain API key entry.
                login_dead = true;
                ui.progress(&format!("Browser sign-in unavailable ({error})."));
                if manual.is_none() {
                    arm_seen = true;
                    manual = Some(Box::pin(prompt_non_empty(ui, FALLBACK_PROMPT)));
                }
            }
            Step::Armed => {
                arm_seen = true;
                manual = Some(Box::pin(prompt_non_empty(ui, BROWSER_PROMPT)));
            }
            Step::Manual(line) => {
                let Some(api_key) = line else {
                    return TraceLoginOutcome::Cancelled;
                };
                // A cancelled surface never authenticates (the check before the access request and
                // the credential write).
                if ui.is_cancelled() {
                    return TraceLoginOutcome::Cancelled;
                }
                // The manual path: stop the browser flow (the login future above
                // is dropped when this branch wins) and check the pasted key.
                return manual_login(inputs, ui, &api_key).await;
            }
        }
    }
}

/// The prompt repeats until a non-empty line arrives; a closed input cancels.
async fn prompt_non_empty(ui: &dyn TracesLoginUi, prompt: &str) -> Option<String> {
    loop {
        let line = ui.prompt_line(prompt).await?;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
}

/// The manual-key path: show progress, check access, and map a denial to the flow's error row.
async fn manual_login(
    inputs: &TracesLoginInputs<'_>,
    ui: &dyn TracesLoginUi,
    api_key: &str,
) -> TraceLoginOutcome {
    ui.progress("Checking Prime Agent trace access...");
    match check_prime_agent_traces_access(
        inputs.http,
        &resolve_traces_base_url(None),
        api_key,
        DEFAULT_REQUEST_TIMEOUT_MS,
    )
    .await
    {
        Ok(()) => complete_login(inputs, api_key),
        Err(PrimeAccessError::Denied(failure)) => TraceLoginOutcome::Error(format!(
            "Failed to login to {}: Prime API key does not have Prime Agent trace access ({})",
            PRIME_AGENT_TRACES_PROVIDER_NAME,
            failure.format()
        )),
        Err(PrimeAccessError::Failed(message)) => TraceLoginOutcome::Error(format!(
            "Failed to login to {PRIME_AGENT_TRACES_PROVIDER_NAME}: {message}"
        )),
    }
}

/// Store the key and report the status row.
fn complete_login(inputs: &TracesLoginInputs<'_>, api_key: &str) -> TraceLoginOutcome {
    let mut auth = AuthStorage::create(inputs.agent_dir);
    auth.set(
        PRIME_AGENT_TRACES_PROVIDER_ID,
        AuthCredential::ApiKey {
            key: api_key.to_string(),
            prime_team: None,
        },
    );
    if let Some(error) = auth.drain_errors().pop() {
        return TraceLoginOutcome::Error(format!(
            "Failed to login to {PRIME_AGENT_TRACES_PROVIDER_NAME}: {error}"
        ));
    }
    TraceLoginOutcome::Status(format!(
        "Saved API key for {}. Credentials saved to {}",
        PRIME_AGENT_TRACES_PROVIDER_NAME,
        inputs.agent_dir.join("auth.json").display()
    ))
}

/// The inline-panel surface: the progress lines, the auth URL, and the paste prompt drive the auth
/// panel through the request channel.
struct PanelTracesLoginUi {
    panel: pa_tui::auth_panel::AuthPanelHandle,
}

impl PanelTracesLoginUi {
    fn new(panel: pa_tui::auth_panel::AuthPanelHandle) -> Self {
        PanelTracesLoginUi { panel }
    }
}

impl TracesLoginUi for PanelTracesLoginUi {
    fn progress(&self, message: &str) {
        self.panel.progress(message);
    }

    fn is_cancelled(&self) -> bool {
        self.panel.cancelled()
    }

    fn on_auth(&self, url: &str, instructions: &str) {
        self.panel.auth_url(url, Some(instructions));
        pa_core::platform::browser::open_in_browser(url);
    }

    fn prompt_line(
        &self,
        prompt: &str,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        let panel = self.panel.clone();
        let prompt = prompt.to_string();
        Box::pin(async move {
            panel
                .paste_prompt(&prompt, PastePromptTone::Muted, PasteStyle::Visible)
                .await
        })
    }
}
