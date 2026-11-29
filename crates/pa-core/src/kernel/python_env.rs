//! Python subprocess environment: inherited path overrides must not turn a
//! repository into interpreter startup code before the user has acted.

use std::collections::HashMap;
#[cfg(not(windows))]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;

/// Reject executable search paths inside the opened repository, even when the
/// session cwd is a subdirectory. An ancestor can also expose project files.
fn path_starts_with(path: &Path, project: &Path) -> bool {
    #[cfg(windows)]
    {
        // Windows paths are case-insensitive, including when the input uses
        // different casing from the spelling returned by canonicalize.
        let project = project.to_string_lossy().to_lowercase();
        let path = path.to_string_lossy().to_lowercase();
        let project = Path::new(&project);
        let path = Path::new(&path);
        path.starts_with(project)
    }
    #[cfg(not(windows))]
    {
        path.starts_with(project)
    }
}

fn paths_overlap(path: &Path, project: &Path) -> bool {
    path_starts_with(path, project) || path_starts_with(project, path)
}

pub(crate) fn safe_path(path: &Path, project: Option<&Path>) -> bool {
    safe_path_with_mode(path, project, false)
}

/// An ancestor PATH entry is safe for direct executable lookup only when the
/// selected executable itself resolves outside the project.
pub(crate) fn safe_executable_path(path: &Path, project: Option<&Path>) -> bool {
    safe_path_with_mode(path, project, true)
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    path_starts_with(left, right) && path_starts_with(right, left)
}

fn safe_path_with_mode(path: &Path, project: Option<&Path>, allow_ancestor: bool) -> bool {
    let Some(project) = project else {
        return false;
    };
    let Ok(project) = project.canonicalize() else {
        return false;
    };
    let repository_roots: Vec<_> = project
        .ancestors()
        .filter(|ancestor| ancestor.join(".git").exists())
        .collect();
    if !path.is_absolute() {
        return false;
    }
    let Ok(canonical_path) = path.canonicalize() else {
        return false;
    };
    // An unmarked filesystem root is not a repository. Requiring a candidate
    // outside it would reject every installed executable on that volume.
    if repository_roots.is_empty() && project.parent().is_none() {
        return true;
    }
    let boundaries = if repository_roots.is_empty() {
        vec![project.as_path()]
    } else {
        repository_roots
    };
    !boundaries.into_iter().any(|boundary| {
        if allow_ancestor {
            path_starts_with(path, boundary) || path_starts_with(&canonical_path, boundary)
        } else {
            paths_overlap(path, boundary) || paths_overlap(&canonical_path, boundary)
        }
    })
}

/// The single global uv install is a trusted executable even when HOME is an
/// enclosing Git checkout. No other HOME path receives this exception.
pub(crate) fn safe_home_uv(path: &Path, project: Option<&Path>) -> bool {
    safe_home_uv_with_home(path, project, pa_types::platform::home_dir().as_deref())
}

fn safe_home_uv_with_home(path: &Path, project: Option<&Path>, home: Option<&Path>) -> bool {
    let (Some(project), Some(home)) = (project, home) else {
        return false;
    };
    let (Ok(project), Ok(canonical_home)) = (project.canonicalize(), home.canonicalize()) else {
        return false;
    };
    let tools = home.join(".local/bin");
    let Ok(canonical_tools) = tools.canonicalize() else {
        return false;
    };
    let uv_name = if cfg!(windows) { "uv.exe" } else { "uv" };
    let Ok(canonical_uv) = path.canonicalize() else {
        return false;
    };
    if !path.is_absolute()
        || !paths_equal(path, &tools.join(uv_name))
        || !paths_equal(&canonical_tools, &canonical_home.join(".local/bin"))
        || !paths_equal(&canonical_uv, &canonical_tools.join(uv_name))
    {
        return false;
    }
    let nearest_checkout = project
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists());
    // An unmarked filesystem root is not a repository boundary. Mirrors
    // safe_path_with_mode: a first-time setup launched from `/` must still
    // find the home uv.
    if nearest_checkout.is_none() && project.parent().is_none() {
        return true;
    }
    let active_boundary = nearest_checkout.unwrap_or(&project);
    !path_starts_with(&canonical_uv, active_boundary)
}

/// Drop ambient Python import roots after caller overrides are applied.
/// Python imports sitecustomize before the kernel can check it.
pub(crate) fn sanitize_python_env(env: &mut HashMap<OsString, OsString>) {
    for name in [
        "PYTHONPATH",
        "PYTHONHOME",
        "PYTHONUSERBASE",
        "PYTHONNOUSERSITE",
    ] {
        // Windows environment names are case-insensitive. On Unix, a
        // lowercase name is a separate variable that Python ignores.
        let keys: Vec<_> = env
            .keys()
            .filter(|key| {
                #[cfg(windows)]
                {
                    key.to_string_lossy().eq_ignore_ascii_case(name)
                }
                #[cfg(not(windows))]
                {
                    key.as_os_str() == OsStr::new(name)
                }
            })
            .cloned()
            .collect();
        for key in keys {
            env.remove(&key);
        }
    }
    env.insert(OsString::from("PYTHONNOUSERSITE"), OsString::from("1"));
}

pub(crate) fn inherited_python_env() -> HashMap<OsString, OsString> {
    let mut env = std::env::vars_os().collect();
    sanitize_python_env(&mut env);
    env
}

/// `uv` probes Python executables on PATH while creating a venv. Exclude
/// relative and repository entries before it can execute a checked-in binary.
pub(crate) fn sanitize_uv_path(env: &mut HashMap<OsString, OsString>, project: Option<&Path>) {
    // These overrides can redirect managed-Python discovery into a checkout
    // even after PATH has been filtered.
    for name in [
        "UV_PYTHON_SEARCH_PATH",
        "UV_PYTHON_INSTALL_DIR",
        "UV_PYTHON",
        "UV_PYTHON_PREFERENCE",
        "UV_MANAGED_PYTHON",
        "UV_NO_MANAGED_PYTHON",
        "UV_SYSTEM_PYTHON",
        "VIRTUAL_ENV",
        "CONDA_PREFIX",
    ] {
        env.retain(|key, _| {
            #[cfg(windows)]
            {
                !key.to_string_lossy().eq_ignore_ascii_case(name)
            }
            #[cfg(not(windows))]
            {
                key.as_os_str() != OsStr::new(name)
            }
        });
    }
    let keys: Vec<_> = env
        .keys()
        .filter(|key| {
            #[cfg(windows)]
            {
                key.to_string_lossy().eq_ignore_ascii_case("PATH")
            }
            #[cfg(not(windows))]
            {
                key.as_os_str() == OsStr::new("PATH")
            }
        })
        .cloned()
        .collect();
    let entries: Vec<_> = keys
        .iter()
        .filter_map(|key| env.get(key))
        .flat_map(|value| std::env::split_paths(value))
        .filter(|path| safe_path(path, project))
        .collect();
    for key in keys {
        env.remove(&key);
    }
    if !entries.is_empty()
        && let Ok(value) = std::env::join_paths(entries)
    {
        env.insert(OsString::from("PATH"), value);
    }
}
