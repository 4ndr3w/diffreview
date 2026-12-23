//! Command line argument parsing.

use std::fmt;

use crate::forgejo::PrRef;

/// The set of revisions the diff should be computed between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Changes introduced by a single revision: `<rev>^` -> `<rev>`.
    ///
    /// A revision with no parent (a root commit) is diffed against the empty tree.
    Commit(String),
    /// Changes between two revisions, given as two separate arguments.
    TwoRevs(String, String),
    /// A rev range expression such as `main..feature`, passed through to git verbatim.
    Range(String),
    /// Changes staged in the index.
    Staged,
    /// Uncommitted changes in the working tree.
    Worktree,
    /// A forgejo pull request, addressed by its web URL. Its diff is fetched
    /// over the instance's API; no git command runs for it.
    PullRequest(PrRef),
}

/// Everything the program needs to know to render a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub target: Target,
    /// Number of unchanged lines to keep around each change.
    pub context: u32,
    pub ignore_all_space: bool,
    pub no_renames: bool,
    /// Split the diff into review steps with a model as soon as it opens.
    pub analyze: bool,
    pub config: Option<std::path::PathBuf>,
    pub mouse: bool,
    /// Model flags; unset values fall back to environment, TOML, then defaults.
    pub ai: AiOptions,
    /// Print the split and exit instead of opening the UI.
    pub dump_plan: bool,
    /// Write the review's comments to this file when the UI closes.
    pub comments_out: Option<std::path::PathBuf>,
    /// Token for a forgejo pull request; overrides the environment, config
    /// file and matching tea login. Needed to post comments.
    pub pr_token: Option<String>,
}

/// Command line overrides for the model endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AiOptions {
    /// `--no-ai` turns the model off entirely.
    pub disabled: bool,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    /// Largest patch sent to the planner whole.
    pub max_input: Option<usize>,
    /// Summaries generated at once.
    pub concurrency: Option<usize>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            target: Target::Worktree,
            context: 3,
            ignore_all_space: false,
            no_renames: false,
            analyze: false,
            config: None,
            mouse: true,
            ai: AiOptions::default(),
            dump_plan: false,
            comments_out: None,
            pr_token: None,
        }
    }
}

/// Why parsing the command line did not produce [`Options`].
#[derive(Debug, PartialEq, Eq)]
pub enum CliError {
    /// `-h` / `--help` was requested. Print the usage and exit successfully.
    Help,
    /// `-V` / `--version` was requested. Print the version and exit successfully.
    Version,
    /// `models [VENDOR]` was requested. Print catalog references and exit
    /// successfully; no config, repository or credential is read.
    Models(Option<String>),
    /// Anything else: print the message to stderr and exit with a failure code.
    Failure(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CliError::Help => f.write_str("help requested"),
            CliError::Version => f.write_str("version requested"),
            CliError::Models(_) => f.write_str("models listing requested"),
            CliError::Failure(message) => f.write_str(message),
        }
    }
}

pub const USAGE: &str = "\
diffreview — review a git diff or a forgejo pull request in the terminal

USAGE:
    diffreview [OPTIONS] [REVISION]
    diffreview [OPTIONS] <FROM> <TO>
    diffreview [OPTIONS] <PULL-REQUEST-URL>
    diffreview models [VENDOR]     List catalog models (see QUERIES)

ARGS:
    <REVISION>    The revision to review. Shows the changes that revision
                  introduced, i.e. `git diff <REVISION>^ <REVISION>`.
                  With no revision, reviews unstaged changes in the working tree,
                  including new files that are not ignored.
    <FROM> <TO>   Two revisions; shows everything between them.
                  A range such as `main..feature` or `main...feature` may also
                  be given as a single argument.
    <PULL-REQUEST-URL>
                  A forgejo pull request, e.g.
                  https://github.com/4ndr3w/diffreview/pull/12. Its diff
                  is fetched over the instance's API — no git command runs —
                  and comments typed in the UI are posted to the pull request
                  (see PULL REQUESTS).

OPTIONS:
    -s, --staged            Review the changes staged in the index
    --worktree              Review unstaged changes and new files (the default)
    -U, --context <N>       Lines of context around each change [default: 3]
    -w, --ignore-all-space  Ignore changes in amount of whitespace
        --no-renames        Do not detect renames
        --config <PATH>     Read TOML from PATH [default: ~/.config/diffreview]
        --comments-out <PATH>
                            Write the comments to PATH on exit, replacing it;
                            left empty when there are none
        --no-mouse         Disable mouse clicks and wheel scrolling
        --pr-token <TOKEN>  Token for the forgejo instance hosting a pull
                            request URL; needed to post comments. Falls back
                            to DIFFREVIEW_PR_TOKEN, `[forgejo] token`, then a
                            personal access token from a matching tea login.

PULL REQUESTS:
    Given a pull request URL, diffreview fetches the metadata and the unified
    diff from `{host}/api/v1/repos/{owner}/{repo}/pulls/{n}` and its `.diff`
    route. Reading works without a token for public repositories; posting
    comments needs one. A saved tea token is used only when the PR URL matches
    the login's scheme, hostname and port. With a token, Enter on a line posts
    the comment to the pull request as a review comment, editing it updates
    it, and emptying it deletes it. Without one, comments stay local, exactly
    as in a git review. `-U`, `-w` and `--no-renames` do not apply: the
    instance decides the diff's shape.

SPLITTING (see also OPENAI_BASE_URL, OPENAI_MODEL, OPENAI_API_KEY):
    -a, --analyze           Split the diff into review steps with a model
        --no-ai             Never call a model
        --api-base <URL>    OpenAI-compatible endpoint for bare ids [default: http://127.0.0.1:8080/v1]
        --model <ID>        Bare id, vendor/model for an API provider.
                            [default: first chat model the endpoint lists]
        --api-key <KEY>     Credential for the endpoint
        --max-input <N>     Largest patch sent whole to the planner [default: 200000]
        --concurrency <N>   Step summaries generated at once [default: 1]
        --dump-plan         Print the split as text and exit, without the UI

    -h, --help              Print this message
    -V, --version           Print version information

QUERIES:
    models [VENDOR]         Print every model in the catalog as vendor/model,
                            one per line, sorted; VENDOR keeps only that
                            vendor's models, matched without regard to case.
                            Runs before config and git are read, so it works
                            anywhere.

KEYBINDINGS:
    j / k                 Move down / up
    h / l                 Focus the file list / the diff
    Tab / Shift-Tab       Cycle panes: steps, files, summary, diff
    a                     Split the diff with the model
    1-9, ]s / [s          Jump to a step / the next or previous step
    x                     Show every file, or only the selected step's
    s                     Show / hide the summary pane
    F                     Draw / show the diff's data-flow graph; in it, j/k
                          select an edge, Enter jumps to its hunk, d/u and
                          gg/G scroll, y copies Mermaid, r redraws, Esc closes
    Ctrl-d / Ctrl-u       Half page down / up
    Ctrl-f / Ctrl-b       Full page down / up
    gg / G                Jump to the top / bottom
    ]c / [c               Jump to the next / previous hunk
    zc / zo / zM / zR     Fold hunk / unfold hunk / fold all / unfold all
    /                     Search the diff, n and N to jump between matches
    Enter                 Annotate the current diff line, or focus the next pane
    ?                     Toggle this help
    q                     Quit

EXAMPLES:
    diffreview                 Review unstaged changes in the working tree
    diffreview HEAD            Review the HEAD commit
    diffreview HEAD~1          Review the previous commit
    diffreview main..feature   Review everything on feature that is not on main
    diffreview --staged        Review what is about to be committed
    diffreview https://git.example.com/o/r/pulls/12
                               Review a forgejo pull request and post comments
    diffreview models          List every catalog model as vendor/model
";

/// Parse `args` (everything after the program name) into [`Options`].
pub fn parse(args: &[String]) -> Result<Options, CliError> {
    // A query subcommand comes first and short-circuits everything else: it
    // needs no config, repository or terminal. `-- models` still reviews a
    // revision literally named `models`.
    if args.first().map(String::as_str) == Some("models") {
        let rest = &args[1..];
        if rest.len() > 1 || rest.iter().any(|arg| arg.starts_with('-')) {
            return Err(CliError::Failure(
                "usage: diffreview models [VENDOR]".to_string(),
            ));
        }
        return Err(CliError::Models(rest.first().cloned()));
    }

    let mut options = Options::default();
    let mut positionals: Vec<String> = Vec::new();
    let mut staged = false;
    let mut worktree = false;
    let mut only_positional = false;

    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if only_positional {
            positionals.push(arg.clone());
            continue;
        }

        // Long options that take a value, written as `--context=4`.
        if let Some(value) = arg.strip_prefix("--context=") {
            options.context = parse_context(value)?;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--max-input=") {
            options.ai.max_input = Some(parse_count(value, "--max-input")?);
            continue;
        }
        if let Some(value) = arg.strip_prefix("--concurrency=") {
            options.ai.concurrency = Some(parse_count(value, "--concurrency")?);
            continue;
        }

        /// Take the next argument as this option's value.
        macro_rules! value {
            ($arg:expr) => {
                iter.next()
                    .ok_or_else(|| CliError::Failure(format!("{} requires a value", $arg)))?
            };
        }

        match arg.as_str() {
            "--" => only_positional = true,
            "-h" | "--help" => return Err(CliError::Help),
            "-V" | "--version" => return Err(CliError::Version),
            "-s" | "--staged" | "--cached" => staged = true,
            "--worktree" | "--unstaged" => worktree = true,
            "-w" | "--ignore-all-space" => options.ignore_all_space = true,
            "--no-renames" => options.no_renames = true,
            "--config" => options.config = Some(value!(arg).into()),
            "--comments-out" => options.comments_out = Some(value!(arg).into()),
            "--no-mouse" => options.mouse = false,
            "--pr-token" => options.pr_token = Some(value!(arg).clone()),
            "-a" | "--analyze" => options.analyze = true,
            "--no-ai" | "--offline" => options.ai.disabled = true,
            "--dump-plan" => options.dump_plan = true,
            "--api-base" => options.ai.base_url = Some(value!(arg).clone()),
            "--model" => options.ai.model = Some(value!(arg).clone()),
            "--api-key" => options.ai.api_key = Some(value!(arg).clone()),
            "--max-input" => options.ai.max_input = Some(parse_count(value!(arg), "--max-input")?),
            "--concurrency" => {
                options.ai.concurrency = Some(parse_count(value!(arg), "--concurrency")?)
            }
            "-U" | "--context" => {
                options.context = parse_context(value!(arg))?;
            }
            other if other.starts_with('-') && other.len() > 1 => {
                // Short flag bundle, e.g. `-U5`.
                if let Some(value) = other.strip_prefix("-U") {
                    options.context = parse_context(value)?;
                } else {
                    return Err(CliError::Failure(format!("unknown option: {other}")));
                }
            }
            other => positionals.push(other.to_string()),
        }
    }

    if staged && worktree {
        return Err(CliError::Failure(
            "--staged and --worktree are mutually exclusive".to_string(),
        ));
    }
    if (staged || worktree) && !positionals.is_empty() {
        return Err(CliError::Failure(
            "--staged and --worktree do not take a revision".to_string(),
        ));
    }
    if options.analyze && options.ai.disabled {
        return Err(CliError::Failure(
            "--analyze and --no-ai are mutually exclusive".to_string(),
        ));
    }
    if options.dump_plan && options.ai.disabled {
        return Err(CliError::Failure(
            "--dump-plan needs a model; --no-ai rules one out".to_string(),
        ));
    }

    if options.dump_plan && options.comments_out.is_some() {
        return Err(CliError::Failure(
            "--comments-out needs the UI; --dump-plan does not open it".to_string(),
        ));
    }

    options.target = if staged {
        Target::Staged
    } else if worktree {
        Target::Worktree
    } else {
        match positionals.len() {
            // No arguments at all: review unstaged changes in the working tree.
            0 => Target::Worktree,
            1 => {
                let revision = positionals[0].clone();
                if is_pull_request_url(&revision) {
                    Target::PullRequest(PrRef::parse(&revision).map_err(CliError::Failure)?)
                } else if revision.contains("..") {
                    Target::Range(revision)
                } else {
                    Target::Commit(revision)
                }
            }
            2 => {
                if positionals.iter().any(|arg| is_pull_request_url(arg)) {
                    return Err(CliError::Failure(
                        "a pull request URL cannot be combined with revisions".to_string(),
                    ));
                }
                Target::TwoRevs(positionals[0].clone(), positionals[1].clone())
            }
            count => {
                return Err(CliError::Failure(format!(
                    "expected at most two revisions, got {count}"
                )));
            }
        }
    };

    Ok(options)
}

/// Whether a positional argument addresses a forgejo pull request by URL.
fn is_pull_request_url(arg: &str) -> bool {
    arg.starts_with("http://") || arg.starts_with("https://")
}

fn parse_context(value: &str) -> Result<u32, CliError> {
    let context: u32 = value
        .parse()
        .map_err(|_| CliError::Failure(format!("invalid context width: {value}")))?;
    if context > 10_000 {
        return Err(CliError::Failure(format!(
            "context width is unreasonably large: {context}"
        )));
    }
    Ok(context)
}

fn parse_count(value: &str, flag: &str) -> Result<usize, CliError> {
    let count: usize = value
        .parse()
        .map_err(|_| CliError::Failure(format!("invalid {flag} value: {value}")))?;
    if count == 0 {
        return Err(CliError::Failure(format!("{flag} must be at least 1")));
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(args: &[&str]) -> Options {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse(&args).expect("parse should succeed")
    }

    #[test]
    fn no_arguments_reviews_worktree() {
        assert_eq!(parse(&[]).unwrap().target, Target::Worktree);
    }

    #[test]
    fn comments_out_takes_a_path_and_needs_the_ui() {
        assert_eq!(opts(&[]).comments_out, None);
        assert_eq!(
            opts(&["--comments-out", "a b.txt", "HEAD"]).comments_out,
            Some("a b.txt".into())
        );
        assert!(parse(&["--comments-out".into()]).is_err());
        assert!(parse(&["--comments-out", "x", "--dump-plan"].map(String::from)).is_err());
    }

    #[test]
    fn the_models_subcommand_short_circuits() {
        assert_eq!(parse(&["models".into()]), Err(CliError::Models(None)));
        assert_eq!(
            parse(&["models".into(), "anthropic".into()]),
            Err(CliError::Models(Some("anthropic".into())))
        );
    }

    #[test]
    fn the_models_subcommand_takes_at_most_a_vendor() {
        for extra in [vec!["a", "b"], vec!["--help"], vec!["-s"]] {
            let args: Vec<String> = std::iter::once("models".to_string())
                .chain(extra.into_iter().map(String::from))
                .collect();
            assert!(
                matches!(parse(&args), Err(CliError::Failure(_))),
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_revision_named_models_is_still_a_revision() {
        // Only a first-position `models` is the subcommand.
        let options = opts(&["--", "models"]);
        assert_eq!(options.target, Target::Commit("models".into()));
        let staged = parse(&["-s".into(), "models".into()]);
        assert!(!matches!(staged, Err(CliError::Models(_))), "{staged:?}");
    }

    #[test]
    fn single_revision() {
        assert_eq!(opts(&["HEAD~1"]).target, Target::Commit("HEAD~1".into()));
    }

    #[test]
    fn two_revisions() {
        let options = opts(&["main", "feature"]);
        assert_eq!(
            options.target,
            Target::TwoRevs("main".into(), "feature".into())
        );
    }

    #[test]
    fn range_as_single_argument() {
        assert_eq!(
            opts(&["main..feature"]).target,
            Target::Range("main..feature".into())
        );
        assert_eq!(
            opts(&["main...feature"]).target,
            Target::Range("main...feature".into())
        );
    }

    #[test]
    fn staged_and_worktree() {
        assert_eq!(opts(&["--staged"]).target, Target::Staged);
        assert_eq!(opts(&["-s"]).target, Target::Staged);
        assert_eq!(opts(&["--worktree"]).target, Target::Worktree);
    }

    #[test]
    fn context_width_forms() {
        assert_eq!(opts(&["-U", "5"]).context, 5);
        assert_eq!(opts(&["-U5"]).context, 5);
        assert_eq!(opts(&["--context", "8"]).context, 8);
        assert_eq!(opts(&["--context=8"]).context, 8);
        assert_eq!(Options::default().context, 3);
    }

    #[test]
    fn mouse_is_on_by_default() {
        assert!(opts(&[]).mouse);
        assert!(Options::default().mouse);
        assert!(!opts(&["--no-mouse"]).mouse);
    }

    #[test]
    fn other_flags() {
        let options = opts(&["-w", "--no-renames"]);
        assert!(options.ignore_all_space);
        assert!(options.no_renames);
    }

    #[test]
    fn splitting_flags() {
        assert!(opts(&["--analyze"]).analyze);
        assert!(opts(&["-a"]).analyze);
        assert!(opts(&["--no-ai"]).ai.disabled);
        assert!(opts(&["--dump-plan"]).dump_plan);
        assert!(!Options::default().analyze);

        let options = opts(&[
            "--api-base",
            "http://example:1/v1",
            "--model",
            "some-model",
            "--api-key",
            "secret",
            "--max-input",
            "1000",
            "--concurrency",
            "3",
        ]);
        assert_eq!(options.ai.base_url.as_deref(), Some("http://example:1/v1"));
        assert_eq!(options.ai.model.as_deref(), Some("some-model"));
        assert_eq!(options.ai.api_key.as_deref(), Some("secret"));
        assert_eq!(options.ai.max_input, Some(1000));
        assert_eq!(options.ai.concurrency, Some(3));
    }

    #[test]
    fn splitting_flag_values_are_validated() {
        assert!(parse(&["--api-base".into()]).is_err());
        assert!(parse(&["--max-input".into(), "0".into()]).is_err());
        assert!(parse(&["--max-input".into(), "abc".into()]).is_err());
        assert!(parse(&["--concurrency=4".into()]).unwrap().ai.concurrency == Some(4));
        assert!(parse(&["-a", "--no-ai"].map(String::from)).is_err());
        assert!(parse(&["--dump-plan", "--no-ai"].map(String::from)).is_err());
    }

    #[test]
    fn double_dash_starts_positionals() {
        let options = opts(&["--", "-weird-ref"]);
        assert_eq!(options.target, Target::Commit("-weird-ref".into()));
    }

    #[test]
    fn a_pull_request_url_is_a_target() {
        let url = "https://github.com/4ndr3w/diffreview/pulls/12";
        let options = opts(&[url]);
        assert_eq!(
            options.target,
            Target::PullRequest(PrRef::parse(url).unwrap())
        );
        // The singular form and a trailing slash parse the same.
        assert_eq!(
            opts(&["https://git.example.com/o/r/pull/3/"]).target,
            Target::PullRequest(PrRef::parse("https://git.example.com/o/r/pull/3").unwrap())
        );
    }

    #[test]
    fn pull_request_urls_do_not_mix_with_revisions() {
        let url = "https://git.example.com/o/r/pulls/1";
        assert!(matches!(
            parse(&[url.into(), "HEAD".into()]),
            Err(CliError::Failure(_))
        ));
        assert!(matches!(
            parse(&["HEAD".into(), url.into()]),
            Err(CliError::Failure(_))
        ));
        assert!(matches!(
            parse(&["-s".into(), url.into()]),
            Err(CliError::Failure(_))
        ));
    }

    #[test]
    fn a_malformed_pull_request_url_fails() {
        // http(s) makes it a pull request argument, so a bad shape is an error
        // rather than a revision named like a URL.
        for arg in [
            "https://git.example.com/o/r",
            "https://git.example.com/o/r/pulls/x",
            "http://",
        ] {
            assert!(
                matches!(parse(&[arg.to_string()]), Err(CliError::Failure(_))),
                "{arg}"
            );
        }
    }

    #[test]
    fn the_pr_token_flag() {
        let options = opts(&["--pr-token", "sekret", "https://h/o/r/pulls/1"]);
        assert_eq!(options.pr_token.as_deref(), Some("sekret"));
        assert_eq!(Options::default().pr_token, None);
    }

    #[test]
    fn help_and_version() {
        assert_eq!(parse(&["--help".into()]), Err(CliError::Help));
        assert_eq!(parse(&["-V".into()]), Err(CliError::Version));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&["--staged", "HEAD"].map(String::from)).is_err());
        assert!(parse(&["-s", "--worktree"].map(String::from)).is_err());
        assert!(parse(&["-U".into()]).is_err());
        assert!(parse(&["-U".into(), "abc".into()]).is_err());
        assert!(parse(&["--nope".into()]).is_err());
        assert!(parse(&["a", "b", "c"].map(String::from)).is_err());
    }
}
