//! diffreview — review a git diff or a forgejo pull request in the terminal.
//!
//! ```text
//! diffreview                review unstaged changes in the working tree
//! diffreview HEAD
//! diffreview HEAD~1
//! diffreview main..feature
//! diffreview --staged
//! diffreview --analyze HEAD      split it into review steps with a model
//! diffreview https://git.example.com/o/r/pulls/12   review a pull request
//! diffreview models              list every catalog model as vendor/model
//! ```

mod ai;
mod annotation;
mod app;
mod cache;
mod cli;
mod config;
mod diff;
mod forgejo;
mod git;
mod graph;
mod split;
mod syntax;
mod tea;
mod theme;
mod ui;

use std::fs::File;
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;

use ratatui::DefaultTerminal;
use ratatui::crossterm::{
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
    execute,
};
use tokio::runtime::Runtime;

use app::App;
use cli::CliError;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    let options = match cli::parse(&args) {
        Ok(options) => options,
        Err(CliError::Help) => {
            print!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Err(CliError::Version) => {
            println!("diffreview {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(CliError::Models(vendor)) => {
            // A pure catalog query: no config, repository, terminal or network.
            match ai::catalog_models(vendor.as_deref()) {
                Ok(models) => {
                    for reference in models {
                        println!("{reference}");
                    }
                    return ExitCode::SUCCESS;
                }
                Err(message) => {
                    eprintln!("diffreview: {message}");
                    return ExitCode::FAILURE;
                }
            }
        }
        Err(CliError::Failure(message)) => {
            eprintln!("diffreview: {message}");
            eprintln!("run `diffreview --help` for usage");
            return ExitCode::FAILURE;
        }
    };

    let settings = match config::Config::load(options.config.as_deref()) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("diffreview: {error}");
            return ExitCode::FAILURE;
        }
    };
    if !ai::AVAILABLE && (options.analyze || options.dump_plan) {
        eprintln!("diffreview: no AI backend was built; enable `--features rig`");
        return ExitCode::FAILURE;
    }
    let auto_split = ai::AVAILABLE && settings.auto_split(&options);
    let pr_token = match &options.target {
        cli::Target::PullRequest(pr) => settings.pr_token(&options, pr),
        _ => None,
    };
    let model = settings.model(&options.ai);

    // Resolve the revisions before touching the terminal, so a bad argument is
    // reported as a plain error message instead of a flash of UI. A pull
    // request URL is fetched over the instance's API; no git command runs.
    let mut pr_client = None;
    let review = match &options.target {
        cli::Target::PullRequest(pr) => match forgejo::open(pr, pr_token) {
            Ok((review, client)) => {
                pr_client = Some(client);
                review
            }
            Err(error) => {
                eprintln!("diffreview: {error}");
                return ExitCode::FAILURE;
            }
        },
        _ => match git::review(&options) {
            Ok(review) => review,
            Err(error) => {
                eprintln!("diffreview: {error}");
                return ExitCode::FAILURE;
            }
        },
    };

    let files = match git::files(&review) {
        Ok(files) => files,
        Err(error) => {
            eprintln!("diffreview: {error}");
            return ExitCode::FAILURE;
        }
    };

    let runtime = match Runtime::new() {
        Ok(runtime) => Arc::new(runtime),
        Err(error) => {
            eprintln!("diffreview: could not start the model runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    // `--dump-plan` prints the split and exits; it needs no terminal.
    if options.dump_plan {
        return dump_plan(&review, &model, &runtime);
    }

    // Opened before the UI so a bad path fails now, not after the review.
    let comments_out = match &options.comments_out {
        Some(path) => match File::create(path) {
            Ok(file) => Some((path, file)),
            Err(error) => {
                eprintln!("diffreview: could not write {}: {error}", path.display());
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let mut app = App::new(review, files, model, runtime);
    if options.ai.disabled || !ai::AVAILABLE {
        app.disable_ai();
    }
    if auto_split {
        app.start_analysis(false);
    }
    if let Some(client) = pr_client {
        app.attach_pull_request(Arc::new(client));
    }
    let result = ratatui::run(|terminal: &mut DefaultTerminal| {
        let capture = InputModes(options.mouse);
        execute!(io::stdout(), EnableBracketedPaste)?;
        if capture.0 {
            execute!(io::stdout(), EnableMouseCapture)?;
        }
        app.run(terminal, options.mouse)
    });
    // Written even when the UI failed, so the comments survive.
    if let Some((path, file)) = comments_out
        && let Err(error) = annotation::export(app.comments(), file)
    {
        eprintln!("diffreview: could not write {}: {error}", path.display());
        return ExitCode::FAILURE;
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // `ratatui::run` restores the terminal even on error, so the
            // message lands on a clean screen.
            let _ = io::stdout().flush();
            eprintln!("diffreview: {error}");
            ExitCode::FAILURE
        }
    }
}

struct InputModes(bool);

impl Drop for InputModes {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        if self.0 {
            let _ = execute!(io::stdout(), DisableMouseCapture);
        }
    }
}

/// Split the diff and print it, then check that the steps add up to the whole.
fn dump_plan(review: &git::Review, config: &ai::Config, runtime: &Arc<Runtime>) -> ExitCode {
    let result = runtime.block_on(async {
        let patch = git::full_patch(review).map_err(|error| error.to_string())?;
        let patches = Arc::new(split::split_patch(&patch));
        if patches.is_empty() {
            return Err("the diff has no changes".to_string());
        }
        let client = Arc::new(
            ai::Client::connect(config.clone())
                .await
                .map_err(|e| e.to_string())?,
        );
        let cache = cache::Cache::splits();
        let (analysis, _) = ai::analyze_cached(client, Arc::clone(&patches), patch, cache, false)
            .await
            .map_err(|error| error.to_string())?;
        Ok::<_, String>((analysis, patches))
    });

    let (analysis, patches) = match result {
        Ok(pair) => pair,
        Err(message) => {
            eprintln!("diffreview: {message}");
            return ExitCode::FAILURE;
        }
    };

    println!("{} · {}", review.title, analysis.verification.label());
    if !analysis.summary.is_empty() {
        println!("\n{}\n", analysis.summary);
    }
    for (index, step) in analysis.steps.iter().enumerate() {
        println!("{}. {}", index + 1, step.title());
        println!("   {}", step.summary);
        if !step.rationale.is_empty() {
            println!("   why: {}", step.rationale);
        }
        for risk in &step.risks {
            println!("   look closely: {risk}");
        }
        let files: Vec<String> = step
            .files()
            .iter()
            .map(|file| patches[*file].path.clone())
            .collect();
        println!("   files: {}", files.join(", "));
        let hunks: Vec<String> = step
            .hunks()
            .iter()
            .map(|(file, hunk)| patches[*file].id(*file, *hunk))
            .collect();
        println!("   hunks: {}", hunks.join(" "));
        println!();
    }

    // Say plainly whether the split is faithful; a partial split is a bug.
    let verification = &analysis.verification;
    if verification.is_complete() {
        println!(
            "verified: the model placed all {1} of {2} hunks in {0} steps, and they reassemble to the original diff",
            verification.steps, verification.assigned, verification.total
        );
        ExitCode::SUCCESS
    } else {
        eprintln!(
            "diffreview: the split is incomplete: {}",
            verification.problems().join("; ")
        );
        ExitCode::FAILURE
    }
}
