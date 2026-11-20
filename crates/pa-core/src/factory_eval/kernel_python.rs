//! Kernel-python resolution (shared by the eval driver and the workflow e2e).

/// A resolved factory-capable kernel python.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactoryKernelPython {
    pub python: std::path::PathBuf,
    /// PYTHONPATH to prepend for this python (`None` keeps the ambient).
    pub python_path: Option<String>,
}

impl FactoryKernelPython {
    /// The interpreter to pin as `PRIME_AGENT_KERNEL_PYTHON`. The kernel
    /// spawn drops an inherited `PYTHONPATH` (repository paths must not reach
    /// interpreter startup), so a candidate that needs one runs through a
    /// wrapper in `dir` that sets it for the kernel alone.
    ///
    /// # Errors
    ///
    /// Returns an error when the wrapper cannot be written.
    pub fn kernel_interpreter(&self, dir: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        let Some(python_path) = &self.python_path else {
            return Ok(self.python.clone());
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
            let wrapper = dir.join("kernel-python-with-path");
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\nexport PYTHONPATH={}\nexec {} \"$@\"\n",
                    quote(python_path),
                    quote(&self.python.to_string_lossy())
                ),
            )?;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))?;
            Ok(wrapper)
        }
        #[cfg(not(unix))]
        {
            let wrapper = dir.join("kernel-python-with-path.cmd");
            std::fs::write(
                &wrapper,
                format!(
                    "@echo off\r\nset \"PYTHONPATH={}\"\r\n\"{}\" %*\r\n",
                    python_path.replace('%', "%%"),
                    self.python.to_string_lossy().replace('%', "%%")
                ),
            )?;
            Ok(wrapper)
        }
    }
}

/// The imports a factory-capable kernel needs: the runtime (with
/// `rlm.factory`, this branch's addition) plus the kernel's default
/// packages.
const FACTORY_KERNEL_REQUIRED_IMPORTS: &str = "rlm.repl, rlm.factory, dill, requests, httpx, yaml, tomli, dotenv, pandas, numpy, scipy, bs4, lxml, pydantic, tyro";

/// Probe one candidate python for factory capability: it must import the
/// runtime and the default packages under the PYTHONPATH it would run
/// with. Bounded at 60s (importing the numeric stack is slow on a cold
/// filesystem); a hang fails the candidate, not the harness.
fn probe_factory_kernel_python(python: &std::path::Path, python_path: Option<&str>) -> bool {
    use std::process::{Command, Stdio};
    let mut command = Command::new(python);
    command
        .arg("-c")
        .arg(format!("import {FACTORY_KERNEL_REQUIRED_IMPORTS}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = python_path {
        command.env("PYTHONPATH", path);
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(_) => return false,
        }
    }
}

/// The checkout-local runtime venv (`prime-agent-runtime/.venv`, an
/// editable install of this checkout) and the runtime source dir used to
/// front-load the shared venv.
///
/// `#[must_use]` because every caller falls back to the shared venv when
/// the checkout-local pieces are absent.
#[must_use]
fn checkout_runtime_dirs() -> (Option<std::path::PathBuf>, Option<std::path::PathBuf>) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(std::path::Path::to_path_buf);
    let runtime_root = root.as_ref().map(|root| root.join("prime-agent-runtime"));
    let venv = runtime_root
        .as_ref()
        .map(|runtime| runtime.join(".venv").join("bin").join("python"))
        .filter(|python| python.exists());
    let source = runtime_root
        .as_ref()
        .map(|runtime| runtime.join("src"))
        .filter(|src| src.join("rlm").is_dir());
    (venv, source)
}

/// The venv interpreter path (the bootstrap's `kernel_venv_python`
/// shape, computed here — never exported from production for a harness
/// helper: the accepted review fix from the TS port kept exactly this
/// class of test-only resolution out of the production surface).
#[must_use]
fn venv_python(venv: &std::path::Path) -> std::path::PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// The XDG fallback dir the kernel bootstrap itself would use when the
/// primary venv parent is not creatable — computed here, never exported
/// from production (the accepted review fix from the TS port: no
/// speculative production surface for a test-only helper).
#[must_use]
fn xdg_kernel_venv_dir() -> std::path::PathBuf {
    let data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .map_or_else(
            || {
                pa_types::platform::home_dir()
                    .unwrap_or_default()
                    .join(".local")
                    .join("share")
            },
            std::path::PathBuf::from,
        );
    data_home.join("prime").join("agent").join("kernel-venv")
}

/// Resolve a factory-capable kernel python following the TS-era harness
/// discipline (#2485): the caller's explicit pin first, then the
/// checkout-local runtime venv, then the shared kernel venv (primary and
/// XDG fallback) with this checkout's runtime source prepended on
/// PYTHONPATH so the kernel provably runs the code under test (the shared
/// venv's installed runtime is not this checkout's). Every candidate is
/// probed; a stale or factory-incapable python is never accepted.
///
/// Returns `None` with `shared_venv_exists: false` when NO shared venv
/// exists anywhere (CI): the standard kernel bootstrap then builds it from
/// this checkout's runtime, which is safe (nothing live depends on it).
/// When a shared venv exists but no candidate probes clean, the caller
/// must fail fast instead of letting the standard bootstrap rebuild the
/// shared venv that live sessions run on.
#[must_use]
pub fn resolve_factory_kernel_python(
    explicit_pin: Option<std::path::PathBuf>,
) -> (Option<FactoryKernelPython>, bool) {
    let (_, checkout_src) = checkout_runtime_dirs();
    let checkout_src = checkout_src.unwrap_or_else(|| {
        // No checkout source: the explicit candidates must stand alone.
        std::path::PathBuf::from("/nonexistent")
    });
    let shared_dirs = [crate::kernel::kernel_venv_dir(), xdg_kernel_venv_dir()];
    let shared_exists = shared_dirs.iter().any(|dir| venv_python(dir).exists());
    let prepend_source = |path: Option<String>| -> Option<String> {
        let source = checkout_src.to_string_lossy().to_string();
        if !checkout_src.join("rlm").is_dir() {
            return path;
        }
        Some(match path {
            Some(existing) => {
                let separator = path_sep();
                format!("{source}{separator}{existing}")
            }
            None => source,
        })
    };
    // 1. The caller's explicit pin: trusted as-is (the pin is the caller's
    // statement that this python is the right one), but still probed.
    if let Some(python) = explicit_pin
        && python.exists()
        && probe_factory_kernel_python(&python, std::env::var("PYTHONPATH").ok().as_deref())
    {
        return (
            Some(FactoryKernelPython {
                python,
                python_path: std::env::var("PYTHONPATH").ok(),
            }),
            shared_exists,
        );
    }
    // 2. The checkout-local runtime venv: an editable install of this
    //    checkout, so it runs the code under test with no injected path.
    let (venv, _) = checkout_runtime_dirs();
    if let Some(python) = venv
        && probe_factory_kernel_python(&python, std::env::var("PYTHONPATH").ok().as_deref())
    {
        return (
            Some(FactoryKernelPython {
                python,
                python_path: std::env::var("PYTHONPATH").ok(),
            }),
            shared_exists,
        );
    }
    // 3. The shared kernel venv (primary, then the XDG fallback): the venv's
    //    installed runtime is not this checkout's (the factory stack is not
    //    released), so this checkout's runtime source is prepended on
    //    PYTHONPATH — the kernel always runs the code under test, with any
    //    caller-provided entries kept after it.
    for dir in shared_dirs {
        let python = venv_python(&dir);
        if !python.exists() {
            continue;
        }
        let python_path = prepend_source(std::env::var("PYTHONPATH").ok());
        if probe_factory_kernel_python(&python, python_path.as_deref()) {
            return (
                Some(FactoryKernelPython {
                    python,
                    python_path,
                }),
                shared_exists,
            );
        }
    }
    (None, shared_exists)
}

fn path_sep() -> &'static str {
    if cfg!(windows) { ";" } else { ":" }
}

/// The venv recipe the fail-fast message carries (the TS-era recipe, still
/// the checkout-local path that runs the code under test).
pub const FACTORY_KERNEL_VENV_RECIPE: &str = "cd prime-agent-runtime && uv venv .venv && uv pip install --python .venv/bin/python -e . dill requests httpx pyyaml tomli python-dotenv pandas numpy scipy beautifulsoup4 lxml pydantic tyro";
