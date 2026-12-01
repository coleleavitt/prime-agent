//! Environment recipes: a repo's `recipe.toml` describing how to build and
//! launch it, so a checkout in a fresh worktree (or a subagent pointed at
//! one) can reproduce the setup without re-deriving the commands. Secrets
//! stay references: the recipe names the environment variables it needs
//! and never stores values.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fs, io};

use serde::Deserialize;

/// The recipe file name, at the project root.
pub const RECIPE_FILE: &str = "recipe.toml";

/// A project's recipe.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Recipe {
    /// A name for the environment; defaults to the directory name.
    pub name: Option<String>,
    pub description: Option<String>,
    /// Run when the sources change: build the project.
    pub build: Option<BuildStep>,
    /// Start the service if it is not already up (idempotent).
    pub launch: Option<LaunchStep>,
    /// Environment references the scripts need.
    pub secrets: Option<Secrets>,
}

/// The build step.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BuildStep {
    /// The build script, run in the project directory.
    pub script: String,
}

/// The launch step.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LaunchStep {
    /// The launch script, run in the project directory.
    pub script: String,
    /// A check that reports whether the environment is already up: exit 0
    /// means running, so the launch script is skipped.
    pub check: Option<String>,
}

/// Secret references: names only, values live in the environment.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Secrets {
    /// Environment variables that must be set before any script runs.
    pub env: Vec<String>,
}

impl Recipe {
    /// Load `recipe.toml` from `project`.
    ///
    /// # Errors
    ///
    /// The file is missing or unreadable, invalid TOML, holds unknown
    /// fields, or fails the structural checks.
    pub fn load(project: &Path) -> io::Result<Recipe> {
        let path = recipe_path(project);
        let text = fs::read_to_string(&path)
            .map_err(|error| io::Error::other(format!("read {}: {error}", path.display())))?;
        let recipe: Recipe = toml::from_str(&text)
            .map_err(|error| io::Error::other(format!("parse {}: {error}", path.display())))?;
        recipe.validate(&path)?;
        Ok(recipe)
    }

    /// The recipe file path for a project.
    #[must_use]
    pub fn path_for(project: &Path) -> PathBuf {
        recipe_path(project)
    }

    /// Structural checks: scripts are non-empty.
    fn validate(&self, path: &Path) -> io::Result<()> {
        let mut problems = Vec::new();
        if let Some(build) = &self.build
            && build.script.trim().is_empty()
        {
            problems.push("build.script is empty".to_string());
        }
        if let Some(launch) = &self.launch
            && launch.script.trim().is_empty()
        {
            problems.push("launch.script is empty".to_string());
        }
        if self.build.is_none() && self.launch.is_none() {
            problems.push("no [build] or [launch] step".to_string());
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "{}: {}",
                path.display(),
                problems.join("; ")
            )))
        }
    }

    /// The recipe's display name.
    #[must_use]
    pub fn display_name(&self, project: &Path) -> String {
        self.name.clone().unwrap_or_else(|| {
            project.file_name().map_or_else(
                || "recipe".to_string(),
                |name| name.to_string_lossy().into_owned(),
            )
        })
    }

    /// The secret references the environment does not provide.
    #[must_use]
    pub fn missing_secrets(&self) -> Vec<String> {
        self.secrets.as_ref().map_or_else(Vec::new, |secrets| {
            secrets
                .env
                .iter()
                .filter(|name| std::env::var(name).is_err())
                .cloned()
                .collect()
        })
    }

    /// Run the build script in `project`; its exit code propagates.
    ///
    /// # Errors
    ///
    /// The recipe has no build step, the script cannot start, or it exits
    /// non-zero.
    pub fn run_build(&self, project: &Path) -> io::Result<()> {
        let script = self
            .build
            .as_ref()
            .map(|build| build.script.as_str())
            .ok_or_else(|| io::Error::other("the recipe has no [build] step"))?;
        run_script(script, project, "build")
    }

    /// Run the launch step in `project`. Returns whether the launch script
    /// ran (`false` means the check reported it already up).
    ///
    /// # Errors
    ///
    /// The recipe has no launch step, a script cannot start, or the launch
    /// script exits non-zero (a failing check is not an error).
    pub fn run_launch(&self, project: &Path) -> io::Result<bool> {
        let launch = self
            .launch
            .as_ref()
            .ok_or_else(|| io::Error::other("the recipe has no [launch] step"))?;
        if let Some(check) = launch.check.as_deref()
            && script_succeeds(check, project)?
        {
            return Ok(false);
        }
        run_script(&launch.script, project, "launch")?;
        Ok(true)
    }
}

/// Run `script` in `project` through bash, inheriting stdio; an exit code
/// other than 0 is an error naming the step.
fn run_script(script: &str, project: &Path, step: &str) -> io::Result<()> {
    let status = spawn(script, project)
        .map_err(|error| io::Error::other(format!("run {step} script: {error}")))?;
    if status.success() {
        Ok(())
    } else if let Some(code) = status.code() {
        Err(io::Error::other(format!(
            "{step} script exited with {code}"
        )))
    } else {
        Err(io::Error::other(format!("{step} script was terminated")))
    }
}

/// Whether a check script says the environment is up: exit 0, and any other
/// exit means not up (a check is allowed to fail).
fn script_succeeds(script: &str, project: &Path) -> io::Result<bool> {
    spawn(script, project)
        .map_err(|error| io::Error::other(format!("run launch check: {error}")))
        .map(|status| status.success())
}

fn spawn(script: &str, project: &Path) -> io::Result<std::process::ExitStatus> {
    Command::new("bash")
        .arg("-c")
        .arg(script)
        .current_dir(project)
        .status()
}

fn recipe_path(project: &Path) -> PathBuf {
    project.join(RECIPE_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let unique = format!("{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(format!("pa-recipe-test-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_recipe(project: &Path, text: &str) {
        fs::write(project.join(RECIPE_FILE), text).unwrap();
    }

    #[test]
    fn a_full_recipe_parses_and_reports_its_parts() {
        let project = scratch("full");
        write_recipe(
            &project,
            r#"
name = "demo"
description = "a test environment"

[build]
script = "cargo build --release"

[launch]
check = "test -f running"
script = "touch running"

[secrets]
env = ["PA_RECIPE_TEST_TOKEN"]
"#,
        );
        let recipe = Recipe::load(&project).unwrap();
        assert_eq!(recipe.display_name(&project), "demo");
        assert_eq!(
            recipe.build.as_ref().unwrap().script,
            "cargo build --release"
        );
        let launch = recipe.launch.as_ref().unwrap();
        assert_eq!(launch.check.as_deref(), Some("test -f running"));
        assert_eq!(recipe.missing_secrets(), vec!["PA_RECIPE_TEST_TOKEN"]);
        fs::remove_dir_all(&project).ok();
    }

    #[test]
    fn build_and_launch_run_and_the_check_skips_a_second_launch() {
        let project = scratch("run");
        write_recipe(
            &project,
            r#"
[build]
script = "echo built > built.txt"

[launch]
check = "test -f up"
script = "touch up"
"#,
        );
        let recipe = Recipe::load(&project).unwrap();
        recipe.run_build(&project).unwrap();
        assert!(project.join("built.txt").is_file());

        assert!(recipe.run_launch(&project).unwrap());
        assert!(project.join("up").is_file());
        assert!(!recipe.run_launch(&project).unwrap());
        fs::remove_dir_all(&project).ok();
    }

    #[test]
    fn unknown_fields_and_empty_recipes_are_rejected() {
        let project = scratch("bad");
        write_recipe(&project, "[build]\nscript = \"\"");
        assert!(Recipe::load(&project).is_err());

        write_recipe(&project, "unknown = 1");
        assert!(Recipe::load(&project).is_err());

        write_recipe(&project, "name = \"empty\"");
        assert!(Recipe::load(&project).is_err());

        let missing = scratch("missing");
        assert!(Recipe::load(&missing).is_err());
        fs::remove_dir_all(&project).ok();
        fs::remove_dir_all(&missing).ok();
    }

    #[test]
    fn a_failing_script_propagates_its_error() {
        let project = scratch("fail");
        write_recipe(&project, "[build]\nscript = \"exit 3\"");
        let recipe = Recipe::load(&project).unwrap();
        let error = recipe.run_build(&project).unwrap_err().to_string();
        assert!(error.contains("exited with 3"), "{error}");
        fs::remove_dir_all(&project).ok();
    }
}
