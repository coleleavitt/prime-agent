//! `prime-agent recipe`: read and run a repo's `recipe.toml` — the build
//! and launch steps and the secret references a worktree fan-out needs.

use std::path::{Path, PathBuf};

use pa_core::recipe::Recipe;

/// The command's exit code.
pub(crate) fn run(args: &[String], cwd: &Path) -> i32 {
    let args = &args[1..];
    let mut project: Option<PathBuf> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--project" => match args.get(index + 1) {
                Some(value) => {
                    project = Some(PathBuf::from(value));
                    index += 2;
                }
                None => return usage("--project needs a directory"),
            },
            other => {
                positional.push(other.to_string());
                index += 1;
            }
        }
    }
    let project_dir = project.unwrap_or_else(|| cwd.to_path_buf());
    let subcommand = positional.first().map(String::as_str).unwrap_or("show");
    match subcommand {
        "show" | "validate" => match Recipe::load(&project_dir) {
            Ok(recipe) => {
                if subcommand == "show" {
                    print_recipe(&recipe, &project_dir);
                } else {
                    println!("{} ok", Recipe::path_for(&project_dir).display());
                }
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        "build" | "launch" | "run" => {
            let recipe = match Recipe::load(&project_dir) {
                Ok(recipe) => recipe,
                Err(error) => {
                    eprintln!("{error}");
                    return 1;
                }
            };
            if let Err(exit) = check_secrets(&recipe) {
                return exit;
            }
            let result = match subcommand {
                "build" => recipe.run_build(&project_dir),
                "launch" => recipe.run_launch(&project_dir).map(|_| ()),
                _ => recipe
                    .run_build(&project_dir)
                    .and_then(|()| recipe.run_launch(&project_dir).map(|_| ())),
            };
            match result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        "help" | "--help" | "-h" => {
            print_help();
            0
        }
        other => usage(&format!("unknown subcommand {other:?}")),
    }
}

fn check_secrets(recipe: &Recipe) -> Result<(), i32> {
    let missing = recipe.missing_secrets();
    if missing.is_empty() {
        Ok(())
    } else {
        eprintln!(
            "missing environment variables: {} (the recipe references them; set them and retry)",
            missing.join(", ")
        );
        Err(1)
    }
}

fn print_recipe(recipe: &Recipe, project: &Path) {
    println!("name:        {}", recipe.display_name(project));
    if let Some(description) = &recipe.description {
        println!("description: {description}");
    }
    println!("file:        {}", Recipe::path_for(project).display());
    if let Some(build) = &recipe.build {
        println!();
        println!("[build]");
        println!("{}", indent(&build.script));
    }
    if let Some(launch) = &recipe.launch {
        println!();
        println!("[launch]");
        if let Some(check) = &launch.check {
            println!("check:");
            println!("{}", indent(check));
        }
        println!("script:");
        println!("{}", indent(&launch.script));
    }
    if let Some(secrets) = &recipe.secrets
        && !secrets.env.is_empty()
    {
        println!();
        println!("secrets env: {}", secrets.env.join(", "));
    }
}

fn indent(script: &str) -> String {
    script
        .lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn usage(message: &str) -> i32 {
    eprintln!(
        "{message}
"
    );
    print_help();
    2
}

fn print_help() {
    println!(
        "usage: prime-agent recipe <show|validate|build|launch|run> [args]

  show                       the recipe this directory's project carries
  validate                   parse the recipe and report problems
  build                      run the build step (after checking secrets)
  launch                     run the idempotent launch step
  run                        build, then launch
  --project DIR              the project to read (default: the cwd)

A recipe is a recipe.toml at the project root: [build] script, [launch]
script with an optional check that reports the environment already up, and
[secrets] env listing environment variables the scripts need (values are
never stored)."
    );
}
