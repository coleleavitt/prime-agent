//! AWS `credential_process` support: a profile in the AWS config file names a command that prints
//! version 1 credential JSON (`AccessKeyId`, `SecretAccessKey`, `SessionToken`, `Expiration`). The
//! result is cached per profile and command until shortly before it expires.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use crate::providers::bedrock::auth::{AwsCredentials, profile_section_matches};

/// Refresh this long before the credentials expire so a request never signs with a dead token.
const REFRESH_MARGIN_SECS: u64 = 300;

struct CachedCredentials {
    credentials: AwsCredentials,
    /// `None` when the process reported no `Expiration` (non-expiring credentials).
    expires_at: Option<u64>,
}

/// Keyed by profile name and command, so an edited `credential_process` never serves the old
/// command's credentials.
static CACHE: LazyLock<Mutex<HashMap<String, CachedCredentials>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// When the process output's `Expiration` says the credentials lapse.
enum Expiry {
    Never,
    At(u64),
    /// Present but not a timestamp we can read: use the credentials once, never cache them.
    Unknown,
}

/// The `credential_process` command of `profile` in an AWS config file.
fn find_command(config: &str, profile: &str) -> Option<String> {
    let mut in_section = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_section = profile_section_matches(trimmed[1..trimmed.len() - 1].trim(), profile);
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=')
            && key.trim() == "credential_process"
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// Seconds since the Unix epoch for an RFC 3339 timestamp (`Z` or a `±HH:MM` offset); fractional
/// seconds are ignored.
fn parse_rfc3339(text: &str) -> Option<u64> {
    let (date, rest) = text.trim().split_once(['T', 't'])?;
    let (time, offset_secs) = if let Some(time) = rest.strip_suffix(['Z', 'z']) {
        (time, 0)
    } else {
        let split = rest.rfind(['+', '-'])?;
        let (time, offset) = rest.split_at(split);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        (time, sign * (hours * 3600 + minutes * 60))
    };
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let mut time_parts = time.split('.').next()?.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || time_parts.next().is_some() || !(1..=12).contains(&month) {
        return None;
    }
    // Howard Hinnant's days_from_civil, the inverse of `auth::civil_from_unix`.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs).ok()
}

/// Parse what a `credential_process` prints (the AWS version 1 JSON document).
fn parse_output(stdout: &[u8]) -> Option<(AwsCredentials, Expiry)> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let credentials = AwsCredentials {
        access_key_id: field("AccessKeyId")?,
        secret_access_key: field("SecretAccessKey")?,
        session_token: field("SessionToken"),
    };
    let expiry = match field("Expiration") {
        None => Expiry::Never,
        Some(text) => parse_rfc3339(&text).map_or(Expiry::Unknown, Expiry::At),
    };
    Some((credentials, expiry))
}

/// Dropping the returned future kills the spawned shell (and the command, when the shell runs it
/// in place), so a caller that stops waiting (cancellation, timeout) is not tied to a stalled
/// `credential_process`.
async fn run(command: &str) -> Option<Vec<u8>> {
    // Like Node's `exec` (the TS SDK's runner): `cmd /d /s /c "<command>"` passed verbatim, since
    // cmd.exe does not understand the MSVC quoting `arg` applies, which breaks quoted paths.
    #[cfg(windows)]
    let mut process = {
        use std::os::windows::process::CommandExt as _;
        let mut process = tokio::process::Command::new("cmd");
        process
            .as_std_mut()
            .raw_arg(format!("/d /s /c \"{command}\""));
        process
    };
    #[cfg(not(windows))]
    let mut process = {
        let mut process = tokio::process::Command::new("sh");
        process.args(["-c", command]);
        process
    };
    // `output()` closes stdin and captures stderr, so neither reaches the TUI.
    let output = process.kill_on_drop(true).output().await.ok()?;
    if !output.status.success() {
        tracing::warn!(
            status = %output.status,
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "AWS credential_process exited unsuccessfully"
        );
        return None;
    }
    Some(output.stdout)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

/// Credentials from `profile`'s `credential_process` in the AWS config file text, served from the
/// cache while they stay valid for more than `REFRESH_MARGIN_SECS`.
pub(crate) async fn credentials_from_process(
    profile: &str,
    config: &str,
) -> Option<AwsCredentials> {
    let now = unix_now();
    let command = find_command(config, profile)?;
    let cache_key = format!("{profile}\0{command}");
    if let Ok(cache) = CACHE.lock()
        && let Some(entry) = cache.get(&cache_key)
        && entry
            .expires_at
            .is_none_or(|expires_at| expires_at > now + REFRESH_MARGIN_SECS)
    {
        return Some(entry.credentials.clone());
    }
    let Some((credentials, expiry)) = run(&command).await.as_deref().and_then(parse_output) else {
        tracing::warn!("AWS credential_process printed no usable credentials");
        return None;
    };
    let expires_at = match expiry {
        Expiry::Never => None,
        Expiry::At(expires_at) => Some(expires_at),
        Expiry::Unknown => Some(now),
    };
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(
            cache_key,
            CachedCredentials {
                credentials: credentials.clone(),
                expires_at,
            },
        );
    }
    Some(credentials)
}
