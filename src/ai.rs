//! Talking to a model: turning a diff into review steps.
//!
//! Two passes over the configured model through [rig] — an OpenAI-compatible
//! server for bare ids, or an API provider named `vendor/model`:
//!
//! 1. A planning pass reads the diff and returns step titles plus the hunk
//!    ids each step owns.
//! 2. A summarising pass writes each step's summary from that step's own text.
//!
//! Neither pass is allowed to invent diff content: the planner only names ids,
//! and [`crate::split`] slices the real hunks back out.
//!
//! A third pass, run on request, draws the data flow the whole diff introduces
//! as a small graph whose edges cite the same hunk ids ([`Client::flow`]).

use std::fmt;
use std::sync::Arc;
#[cfg(feature = "rig")]
use std::time::Duration;

#[cfg(feature = "rig")]
use rig::{
    DynModel,
    catalog::Catalog,
    extractor::ExtractorBuilder,
    operation::Completion,
    providers::{
        openai::{OpenAIConfig, wire::LLAMACPP},
        registry::{ConnectOptions, ProviderId},
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cache::{self, Cache};
use crate::split::{self, FilePatch, RawStep, Step, Verification, all_ids};

pub const AVAILABLE: bool = cfg!(feature = "rig");

/// Where the endpoint lives and how much of it to use.
#[derive(Debug, Clone)]
pub struct Config {
    /// Base URL of an OpenAI-compatible server, `/v1` included. Used for bare
    /// model ids; referenced providers use their own endpoint.
    pub base_url: String,
    /// Model to review with: a bare id served by `base_url`, or a
    /// `vendor/model` reference for Rig. `None` asks `base_url`
    /// what it serves and takes the first chat model listed.
    pub model: Option<String>,
    /// Credential: for the endpoint, or in place of a referenced provider's
    /// key environment. Most local servers ignore it.
    pub api_key: String,
    /// Largest patch, in characters, sent whole to the planner. Beyond this
    /// the planner gets a hunk-level digest instead.
    pub max_input: usize,
    /// Output tokens the planner may use.
    pub plan_tokens: u64,
    /// Output tokens each summary may use. Summaries are short, but a chatty
    /// model needs room to finish the `submit` call.
    pub summary_tokens: u64,
    /// Summaries generated at the same time. Local servers do better at one.
    pub concurrency: usize,
    /// Output tokens the data-flow graph may use.
    pub graph_tokens: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: None,
            api_key: String::new(),
            max_input: 200_000,
            plan_tokens: 8_192,
            summary_tokens: 2_048,
            concurrency: 1,
            graph_tokens: 4_096,
        }
    }
}

/// Why the model could not be used.
#[derive(Debug)]
pub enum AiError {
    /// The request itself failed: unreachable server, bad credential, timeout.
    Request(String),
    /// The model replied, but not with something we can parse.
    #[cfg(feature = "rig")]
    Unparseable(String),
    /// The model replied with nothing at all.
    Empty,
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(message) => write!(f, "model request failed: {message}"),
            #[cfg(feature = "rig")]
            Self::Unparseable(message) => write!(f, "could not read the model's reply: {message}"),
            Self::Empty => write!(f, "the model returned nothing usable"),
        }
    }
}

impl std::error::Error for AiError {}

/// The planner's answer: steps, each naming the hunks it owns.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct Plan {
    /// What the whole change does, in one sentence of at most 25 words.
    pub summary: String,
    /// Steps in the order they should be reviewed.
    pub steps: Vec<PlannedStep>,
}

/// One step as the planner described it.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct PlannedStep {
    /// A short imperative title, e.g. `Add the AST node types`.
    pub title: String,
    /// The ids of the hunks in this step, drawn from the list given in the
    /// prompt. Every id must appear in exactly one step.
    pub hunks: Vec<String>,
}

/// One step's written summary.
///
/// The notes are read in a narrow pane before the diff, so every field asks for
/// a short answer; the pane already shows the step's files and line counts.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct Detail {
    /// A short imperative title; the planner's is a starting point.
    pub title: Option<String>,
    /// What this step changes: one sentence of at most 25 words.
    pub summary: String,
    /// Why the change is needed, in one sentence of at most 20 words; leave out
    /// when the diff already makes it obvious.
    pub rationale: Option<String>,
    /// Things a reviewer should look at closely, each at most 15 words.
    pub risks: Option<Vec<String>>,
}

/// The data flow a diff introduces, as a small directed graph.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct Flow {
    /// How data moves through the change, in one sentence of at most 25 words.
    pub summary: String,
    /// The places data passes through: functions, types, modules, files,
    /// external systems. At most 12.
    pub nodes: Vec<FlowNode>,
    /// Data moving from one node to another. At most 16.
    pub edges: Vec<FlowEdge>,
}

/// One place data passes through.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct FlowNode {
    /// A short unique identifier used by the edges, e.g. `load`.
    pub id: String,
    /// What a reader sees: at most 24 characters, e.g. `Config::load`.
    pub label: String,
    /// One of `fn`, `type`, `module`, `io` or `external`.
    pub kind: Option<String>,
}

/// Data moving from one node to another.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct FlowEdge {
    /// The id of the node the data leaves.
    pub from: String,
    /// The id of the node the data reaches.
    pub to: String,
    /// The data itself, at most 20 characters, e.g. `ai::Config`.
    pub label: String,
    /// What is new or notable about this flow, at most 15 words.
    pub note: Option<String>,
    /// The ids of the hunks that introduce or change this flow, drawn from
    /// the list given in the prompt.
    pub hunks: Vec<String>,
}

const FLOW_RULES: &str = "\
You draw the data flow a git diff introduces or changes, as a small directed \
graph a reviewer reads before the code: where values come from, what carries \
them, and where they end up.

Rules:
- Show only flow the diff adds or changes, plus at most one hop of existing code \
on either side for context.
- Use at most 12 nodes and 16 edges. Prefer fewer: merge trivial hops.
- Nodes are functions, types, modules, files or external systems (the network, \
the disk, the terminal, a subprocess). Node ids are short and unique; labels are \
at most 24 characters.
- An edge goes from where data comes from to where it goes; its label names the \
data in at most 20 characters, such as a type or a field.
- Order the graph from sources to sinks and avoid cycles where honest.
- `hunks` on each edge lists the hunk ids, exactly as written in the prompt, that \
introduce or change that flow. Do not invent ids.
- `summary` describes the flow as a whole in one sentence of at most 25 words.";

const PLANNER_RULES: &str = "\
You split a git diff into a sequence of review steps: small, coherent groups of \
changes that could each be a commit, ordered so each one builds on the last.

Rules:
- Refer to changes only by the hunk ids listed in the prompt, exactly as written \
(such as `1.2` or `3` for a binary file).
- Every listed id must appear in exactly one step. Do not invent ids. Do not \
leave an id out. Do not repeat an id.
- Use between 1 and 6 steps. Group by purpose, not by file: a step may touch \
several files, and one file's hunks may fall in different steps.
- Order the steps as a reader would review them: the foundation first, then what \
it enables, then tests, then docs and build files.
- Titles are short imperative phrases of at most 60 characters.
- `summary` describes the change as a whole in one sentence of at most 25 words.";

const SUMMARY_RULES: &str = "\
You write review notes for one step of a larger diff. They are shown in a narrow \
pane above the diff and read before it, so keep them terse: plain statements, \
nothing decorative.

Rules:
- `summary` says what this step changes: one sentence of at most 25 words, plain \
prose. Do not open with `This step` or restate the step title.
- `rationale` says why the change is needed, in one sentence of at most 20 words. \
Leave it out when the diff makes the reason obvious.
- `risks` lists at most three things a reviewer should check closely, each a \
phrase of at most 15 words: subtle logic, missing tests, behaviour changes, \
unsafe or unchecked code. Leave it empty when there is nothing to flag.
- Name no files: the pane lists them itself.
- Do not restate the diff line by line, do not invent code that is not shown, and \
do not pad the answer with caveats or notes about the notes.";

/// The vendor prefix that names the OpenAI-compatible endpoint explicitly.
const GENERIC_VENDOR: &str = "generic";

/// What a model reference asks for: which endpoint serves it, and what to call it.
#[derive(Debug)]
pub(crate) enum Target {
    /// The OpenAI-compatible server at [`Config::base_url`]; the id is sent as written.
    Generic(String),
    /// A vendor of rig's registry in its own dialect; the full `vendor/model` reference.
    Catalog(String),
}

/// Split a configured model string into its endpoint and the id or reference to use.
///
/// A bare id — or one under [`GENERIC_VENDOR`] — names the OpenAI-compatible
/// server. Other `vendor/model` references use Rig's registry, which also accepts unlisted model IDs.
pub(crate) fn target(model: &str) -> Result<Target, String> {
    let reference = model.trim();
    let Some((vendor, id)) = reference.split_once('/') else {
        return if reference.is_empty() {
            Err(String::from(
                "the model is empty: set `model` to a model id or to `vendor/model`",
            ))
        } else {
            Ok(Target::Generic(reference.to_string()))
        };
    };
    if vendor.is_empty() || id.is_empty() {
        return Err(format!(
            "`{reference}` is not a model reference: use a bare model id for the \
             OpenAI-compatible endpoint, or `vendor/model` such as \
             `anthropic/claude-sonnet-4-5`"
        ));
    }
    if vendor == GENERIC_VENDOR {
        return Ok(Target::Generic(id.to_string()));
    }
    #[cfg(feature = "rig")]
    if ProviderId::catalog(vendor).is_none() {
        return Err(format!(
            "unknown model vendor `{vendor}`: use a bare id for the OpenAI-compatible \
             endpoint, `{GENERIC_VENDOR}/<id>` to name it, or a vendor of rig's registry \
             such as anthropic, gemini, ollama or openai"
        ));
    }
    // Without Rig's registry, keep accepting syntactically valid references in
    // shared config files. Check backend availability only when one is used.
    Ok(Target::Catalog(reference.to_string()))
}

/// Every model in rig's built-in catalog as a `vendor/model` reference, sorted
/// and deduplicated; `vendor`, when given, keeps only that vendor's models,
/// matched without regard to case. This is the vocabulary `target` accepts for
/// [`Target::Catalog`], readable without a server, repository or credential.
#[cfg(feature = "rig")]
pub fn catalog_models(vendor: Option<&str>) -> Result<Vec<String>, &'static str> {
    let mut references: Vec<String> = Catalog::builtin()
        .iter()
        .filter(|spec| {
            vendor.is_none_or(|wanted| spec.provider.vendor().eq_ignore_ascii_case(wanted))
        })
        .map(|spec| format!("{}/{}", spec.provider.vendor(), spec.id))
        .collect();
    references.sort();
    references.dedup();
    Ok(references)
}

#[cfg(not(feature = "rig"))]
pub fn catalog_models(_: Option<&str>) -> Result<Vec<String>, &'static str> {
    Err("the model catalog requires DiffReview built with `--features rig`")
}

#[derive(Debug)]
enum Backend {
    #[cfg(feature = "rig")]
    Rig(DynModel<Completion>),
}

impl Backend {
    fn connect(config: &Config) -> Result<Self, AiError> {
        let model = config.model.as_deref().unwrap_or_default();
        match target(model).map_err(AiError::Request)? {
            #[cfg(feature = "rig")]
            Target::Generic(id) => {
                let openai = OpenAIConfig::with_key(&LLAMACPP, config.api_key.clone())
                    .with_base_url(config.base_url.clone())
                    .client();
                Ok(Self::Rig(openai.chat(id).into()))
            }
            #[cfg(feature = "rig")]
            Target::Catalog(reference) => {
                let mut options = ConnectOptions::new();
                if !config.api_key.trim().is_empty() {
                    options = options.api_key(config.api_key.clone());
                }
                Catalog::builtin()
                    .connect_with(reference.as_str(), options)
                    .map(Self::Rig)
                    .map_err(|error| AiError::Request(error.to_string()))
            }
            #[cfg(not(feature = "rig"))]
            Target::Generic(model) | Target::Catalog(model) => Err(AiError::Request(format!(
                "model `{model}` requires DiffReview built with `--features rig`"
            ))),
        }
    }
}

/// The client, built once and shared by every pass.
#[derive(Debug)]
pub struct Client {
    config: Config,
    backend: Backend,
}

/// The first chat model the server at `base_url` lists, as a [`GENERIC_VENDOR`]
/// reference so an id containing a slash is not read as a vendor. Blocks.
///
/// The OpenAI API has no notion of a default model, so list order decides.
#[cfg(feature = "rig")]
fn served_model(base_url: &str, api_key: &str) -> Result<String, AiError> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let fail = |reason: String| {
        AiError::Request(format!(
            "no model is set, and {url} could not supply one: {reason}"
        ))
    };
    let agent = ureq::Agent::from(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .build(),
    );
    let mut request = agent.get(&url).header("Accept", "application/json");
    if !api_key.trim().is_empty() {
        request = request.header("Authorization", format!("Bearer {api_key}"));
    }
    let body = request
        .call()
        .and_then(|mut response| response.body_mut().read_to_string())
        .map_err(|error| fail(error.to_string()))?;
    let list: serde_json::Value =
        serde_json::from_str(&body).map_err(|error| fail(error.to_string()))?;
    first_chat_model(&list)
        .map(|id| format!("{GENERIC_VENDOR}/{id}"))
        .ok_or_else(|| fail("it lists no chat models".to_string()))
}

/// The first usable id in a `/models` reply. Some servers say what each model
/// can do; one that says it cannot chat, such as an embedder, is passed over.
#[cfg(feature = "rig")]
fn first_chat_model(list: &serde_json::Value) -> Option<&str> {
    list["data"]
        .as_array()?
        .iter()
        .filter(|model| model["capabilities"]["chat"] != false)
        .filter_map(|model| model["id"].as_str())
        .find(|id| !id.trim().is_empty())
}

impl Client {
    /// [`Client::new`], first asking the server for a model when none is set.
    pub async fn connect(config: Config) -> Result<Self, AiError> {
        #[cfg(feature = "rig")]
        let config = if config.model.is_none() {
            tokio::task::spawn_blocking(move || {
                let model = served_model(&config.base_url, &config.api_key)?;
                Ok(Config {
                    model: Some(model),
                    ..config
                })
            })
            .await
            .map_err(|error| AiError::Request(error.to_string()))??
        } else {
            config
        };
        Self::new(config)
    }

    /// Reach the model the config names. A bare id goes to the OpenAI-compatible
    /// server at `base_url` in the llama.cpp dialect, so the request shape
    /// matches what a local server expects; a `vendor/model` reference connects
    /// through rig's registry in that vendor's own dialect, with its key from
    /// the environment unless the config supplies one. Nothing is sent here.
    fn new(config: Config) -> Result<Self, AiError> {
        let backend = Backend::connect(&config)?;
        Ok(Self { config, backend })
    }

    async fn extract<T>(
        &self,
        rules: &str,
        prompt: String,
        max_tokens: u64,
        retries: usize,
    ) -> Result<T, AiError>
    where
        T: JsonSchema + serde::de::DeserializeOwned + Serialize + Send + Sync + 'static,
    {
        #[cfg(not(feature = "rig"))]
        let _ = (rules, prompt, max_tokens, retries);
        match self.backend {
            #[cfg(feature = "rig")]
            Backend::Rig(ref model) => ExtractorBuilder::<T>::new(model.clone())
                .append_preamble(rules)
                .max_tokens(max_tokens)
                .retries(retries)
                .build()
                .extract(prompt)
                .await
                .map_err(classify)
                .map(|reply| reply.output),
        }
    }
    /// Pass one: read the diff, return the steps and the hunk ids in each.
    pub async fn plan(&self, patches: &[FilePatch], patch: &str) -> Result<Plan, AiError> {
        let plan: Plan = self
            .extract(
                PLANNER_RULES,
                prompt_for_plan(patches, patch, self.config.max_input),
                self.config.plan_tokens,
                2,
            )
            .await?;
        if plan.steps.is_empty() {
            return Err(AiError::Empty);
        }
        Ok(plan)
    }

    /// Draw the data flow the whole diff introduces.
    pub async fn flow(&self, patches: &[FilePatch], patch: &str) -> Result<Flow, AiError> {
        let flow = self
            .extract(
                FLOW_RULES,
                prompt_for_flow(patches, patch, self.config.max_input),
                self.config.graph_tokens,
                1,
            )
            .await?;
        clean_flow(flow, patches)
    }

    /// Pass two: write one step's summary from its own text.
    pub async fn summarize(
        &self,
        title: &str,
        files: &[String],
        text: &str,
    ) -> Result<Detail, AiError> {
        let mut prompt = String::from("Step: ");
        prompt.push_str(title);
        if !files.is_empty() {
            prompt.push_str("\nFiles: ");
            prompt.push_str(&files.join(", "));
        }
        prompt.push_str("\n\nDiff for this step:\n");
        prompt.push_str(&bounded(text, self.config.max_input));
        self.extract(SUMMARY_RULES, prompt, self.config.summary_tokens, 1)
            .await
    }
}

/// `text`, cut to `limit` characters with a note when it had to be. A single
/// step is normally well under the limit, but a large refactor is not.
fn bounded(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut head: String = text.chars().take(limit).collect();
    head.push_str("\n\n[diff truncated]");
    head
}

#[cfg(feature = "rig")]
fn classify(error: rig::completion::StructuredOutputError) -> AiError {
    use rig::completion::StructuredOutputError;
    match error {
        StructuredOutputError::EmptyResponse => AiError::Empty,
        StructuredOutputError::Deserialization { output, error } => {
            let tail: String = output.chars().take(400).collect();
            AiError::Unparseable(format!("{error}: {tail}"))
        }
        other => AiError::Request(other.to_string()),
    }
}

/// The diff (whole when it fits, a digest otherwise) followed by every hunk
/// id with its file and header.
fn diff_context(patches: &[FilePatch], patch: &str, max_input: usize) -> String {
    let mut out = String::new();
    if patch.chars().count() <= max_input {
        out.push_str("Diff:\n\n");
        out.push_str(patch);
    } else {
        out.push_str(
            "Diff (abridged to hunk headers; the ids below are still the \
                      complete set):\n\n",
        );
        out.push_str(&digest(patches));
    }
    out.push_str("\n\nHunk ids:\n");
    out.push_str(&legend(patches));
    out
}

/// The planner prompt: the diff and its ids, then the authoritative id list.
fn prompt_for_plan(patches: &[FilePatch], patch: &str, max_input: usize) -> String {
    let mut out = diff_context(patches, patch, max_input);
    out.push_str("\nEvery id above must appear in exactly one step:\n");
    out.push_str(&all_ids(patches).into_iter().collect::<Vec<_>>().join(", "));
    out
}

/// The data-flow prompt: the diff and its ids; edges cite ids from the list.
fn prompt_for_flow(patches: &[FilePatch], patch: &str, max_input: usize) -> String {
    let mut out = diff_context(patches, patch, max_input);
    out.push_str("\nCite only ids from the list above in each edge's `hunks`.\n");
    out
}

/// Keep what a model's graph says that can be drawn and trusted: nodes are
/// deduplicated by id, edges must join known nodes, and hunk ids must exist.
/// A graph with no edges left is [`AiError::Empty`].
pub fn clean_flow(flow: Flow, patches: &[FilePatch]) -> Result<Flow, AiError> {
    let ids = all_ids(patches);
    let mut nodes: Vec<FlowNode> = Vec::new();
    for mut node in flow.nodes {
        node.id = node.id.trim().to_string();
        node.label = node.label.trim().to_string();
        if node.id.is_empty() || nodes.iter().any(|seen| seen.id == node.id) {
            continue;
        }
        if node.label.is_empty() {
            node.label = node.id.clone();
        }
        nodes.push(node);
    }
    let known = |id: &str| nodes.iter().any(|node| node.id == id);
    let edges: Vec<FlowEdge> = flow
        .edges
        .into_iter()
        .filter_map(|mut edge| {
            edge.from = edge.from.trim().to_string();
            edge.to = edge.to.trim().to_string();
            if !known(&edge.from) || !known(&edge.to) {
                return None;
            }
            edge.label = edge.label.trim().to_string();
            edge.note = edge
                .note
                .map(|note| note.trim().to_string())
                .filter(|note| !note.is_empty());
            let mut hunks: Vec<String> = Vec::new();
            for hunk in edge.hunks {
                let hunk = hunk.trim().to_string();
                if ids.contains(&hunk) && !hunks.contains(&hunk) {
                    hunks.push(hunk);
                }
            }
            edge.hunks = hunks;
            Some(edge)
        })
        .collect();
    if edges.is_empty() {
        return Err(AiError::Empty);
    }
    // Drop nodes no edge touches: they would float unconnected in the drawing.
    let nodes = nodes
        .into_iter()
        .filter(|node| {
            edges
                .iter()
                .any(|edge| edge.from == node.id || edge.to == node.id)
        })
        .collect();
    Ok(Flow {
        summary: flow.summary.trim().to_string(),
        nodes,
        edges,
    })
}

/// A hunk-per-line summary of the patch set, for diffs too big to send whole.
fn digest(patches: &[FilePatch]) -> String {
    let mut out = String::new();
    for (file, patch) in patches.iter().enumerate() {
        out.push_str(&format!(
            "{} ({} lines changed)\n",
            patch.path,
            patch.added + patch.removed
        ));
        if patch.whole_file {
            out.push_str("  (no textual changes: binary or mode only)\n");
            continue;
        }
        for (hunk, slice) in patch.hunks.iter().enumerate() {
            out.push_str(&format!(
                "  {} {} (+{} -{})\n",
                patch.id(file, hunk),
                slice.header,
                slice.added,
                slice.removed
            ));
            for line in patch.hunk_text(hunk).lines().skip(1).take(6) {
                out.push_str(&format!("      {line}\n"));
            }
        }
    }
    out
}

/// Every id with its file and hunk header, so the planner can match ids to
/// content without having to count.
fn legend(patches: &[FilePatch]) -> String {
    let mut out = String::new();
    for (file, patch) in patches.iter().enumerate() {
        for (hunk, slice) in patch.hunks.iter().enumerate() {
            out.push_str(&format!(
                "{}  {}  {}\n",
                patch.id(file, hunk),
                patch.path,
                if slice.header.is_empty() {
                    "whole file".to_string()
                } else {
                    slice.header.clone()
                }
            ));
        }
    }
    out
}

/// A finished analysis: the steps, their summaries, and how faithfully they
/// cover the diff.
#[derive(Debug, Deserialize, Serialize)]
pub struct Analysis {
    /// What the whole change is for.
    pub summary: String,
    pub steps: Vec<Step>,
    pub verification: Verification,
    /// Whether every step got its summary.
    pub summarized: bool,
}

impl Analysis {
    /// Turn a planner reply into reviewed steps, filling in each summary.
    ///
    /// Summaries run with at most [`Config::concurrency`] in flight; a step
    /// whose summary fails still appears, with the planner's title.
    pub async fn build(
        client: Arc<Client>,
        patches: &[FilePatch],
        plan: Plan,
    ) -> Result<Self, AiError> {
        let summary = plan.summary.trim().to_string();
        let raw: Vec<RawStep> = plan
            .steps
            .into_iter()
            .map(|step| RawStep {
                title: step.title,
                hunks: step.hunks,
            })
            .collect();
        let (plans, verification) = split::repair(patches, raw);

        // Everything the summarising pass needs, gathered up front.
        let briefs: Vec<(String, Vec<String>, String)> = plans
            .iter()
            .map(|plan| {
                let files = plan
                    .hunks
                    .iter()
                    .map(|(file, _)| patches[*file].path.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                (plan.title.clone(), files, step_text(patches, plan))
            })
            .collect();

        let details = summarize_all(&client, &briefs).await;
        let summarized = details.iter().all(Option::is_some);

        let steps = plans
            .iter()
            .zip(details)
            .map(|(plan, detail)| {
                let (added, removed) = counts(patches, plan);
                // A step whose summary failed still gets reviewed.
                let Some(detail) = detail else {
                    return Step {
                        plan: split::StepPlan {
                            title: plan.title.clone(),
                            hunks: plan.hunks.clone(),
                        },
                        summary: String::from("Summary unavailable for this step."),
                        rationale: String::new(),
                        risks: Vec::new(),
                        added,
                        removed,
                    };
                };
                Step {
                    plan: split::StepPlan {
                        title: detail
                            .title
                            .filter(|title| !title.trim().is_empty())
                            .unwrap_or_else(|| plan.title.clone()),
                        hunks: plan.hunks.clone(),
                    },
                    summary: detail.summary.trim().to_string(),
                    rationale: detail.rationale.unwrap_or_default().trim().to_string(),
                    risks: detail.risks.unwrap_or_default(),
                    added,
                    removed,
                }
            })
            .collect();

        Ok(Self {
            summary,
            steps,
            verification,
            summarized,
        })
    }
}

/// Write every step's summary, keeping at most `concurrency` requests in
/// flight. Results come back in step order; a failed step is `None`.
async fn summarize_all(
    client: &Arc<Client>,
    briefs: &[(String, Vec<String>, String)],
) -> Vec<Option<Detail>> {
    let concurrency = client.config.concurrency.max(1);
    let mut pending: std::collections::VecDeque<usize> = (0..briefs.len()).collect();
    let mut details: Vec<Option<Detail>> = (0..briefs.len()).map(|_| None).collect();
    let mut running = tokio::task::JoinSet::new();

    loop {
        while running.len() < concurrency {
            let Some(index) = pending.pop_front() else {
                break;
            };
            let (title, files, text) = (
                briefs[index].0.clone(),
                briefs[index].1.clone(),
                briefs[index].2.clone(),
            );
            let client = Arc::clone(client);
            running.spawn(async move { (index, client.summarize(&title, &files, &text).await) });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        if let Ok((index, Ok(detail))) = joined {
            details[index] = Some(detail);
        }
    }
    details
}

/// The diff text one step owns, across every file it touches.
fn step_text(patches: &[FilePatch], plan: &split::StepPlan) -> String {
    let mut out = String::new();
    for file in plan.files() {
        let owned = plan.hunks_for(file);
        out.push_str(&patches[file].chunk(&owned));
    }
    out
}

fn counts(patches: &[FilePatch], plan: &split::StepPlan) -> (u64, u64) {
    let mut added = 0;
    let mut removed = 0;
    for (file, hunk) in &plan.hunks {
        if let Some(slice) = patches[*file].hunks.get(*hunk) {
            added += slice.added;
            removed += slice.removed;
        }
    }
    (added, removed)
}

/// Bump when an answer saved by an older build should not be reused: the
/// cached format, how a prompt is assembled, or how a reply is repaired has
/// changed.
const CACHE_VERSION: &str = "1";

/// Everything that shapes a split. `config` must name its model.
fn split_key(config: &Config, patch: &str) -> String {
    cache::key(&[
        CACHE_VERSION,
        PLANNER_RULES,
        SUMMARY_RULES,
        config.model.as_deref().unwrap_or_default(),
        &config.base_url,
        &config.max_input.to_string(),
        &config.plan_tokens.to_string(),
        &config.summary_tokens.to_string(),
        patch,
    ])
}

/// Everything that shapes a data-flow graph. `config` must name its model.
fn flow_key(config: &Config, patch: &str) -> String {
    cache::key(&[
        CACHE_VERSION,
        FLOW_RULES,
        config.model.as_deref().unwrap_or_default(),
        &config.base_url,
        &config.max_input.to_string(),
        &config.graph_tokens.to_string(),
        patch,
    ])
}

/// [`Client::flow`], unless `cache` already has this graph. `fresh` skips the
/// lookup but still saves the result. Also says whether it came from the cache.
pub async fn flow_cached(
    client: &Client,
    patches: &[FilePatch],
    patch: &str,
    cache: Option<Cache>,
    fresh: bool,
) -> Result<(Flow, bool), AiError> {
    let Some(cache) = cache else {
        return Ok((client.flow(patches, patch).await?, false));
    };
    let key = flow_key(&client.config, patch);
    // Cleaned like a reply, so an entry that cannot be drawn is a miss.
    if !fresh
        && let Some(flow) = cache.load(&key)
        && let Ok(flow) = clean_flow(flow, patches)
    {
        return Ok((flow, true));
    }
    let flow = client.flow(patches, patch).await?;
    cache.store(&key, &flow);
    Ok((flow, false))
}

/// [`analyze`], unless `cache` already has this split. `fresh` skips the
/// lookup but still saves the result. Also says whether it came from the cache.
pub async fn analyze_cached(
    client: Arc<Client>,
    patches: Arc<Vec<FilePatch>>,
    patch: String,
    cache: Option<Cache>,
    fresh: bool,
) -> Result<(Analysis, bool), AiError> {
    let Some(cache) = cache else {
        return Ok((analyze(client, patches, patch).await?, false));
    };
    let key = split_key(&client.config, &patch);
    // The panes index by the plan, so one that does not fit is a miss.
    if !fresh
        && let Some(analysis) = cache.load::<Analysis>(&key)
        && split::covers(&patches, analysis.steps.iter().map(|step| &step.plan))
    {
        return Ok((analysis, true));
    }
    let analysis = analyze(client, patches, patch).await?;
    // One with a failed summary is left out, so the next review tries again.
    if analysis.summarized {
        cache.store(&key, &analysis);
    }
    Ok((analysis, false))
}

/// Run the whole analysis: plan the split, then summarise every step.
async fn analyze(
    client: Arc<Client>,
    patches: Arc<Vec<FilePatch>>,
    patch: String,
) -> Result<Analysis, AiError> {
    let plan = client.plan(&patches, &patch).await?;
    Analysis::build(client, &patches, plan).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "\
diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@
 fn main() {
-    old();
+    new();
 }
diff --git a/README.md b/README.md
index 3333333..4444444 100644
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
-old
+new
";

    fn patches() -> Vec<FilePatch> {
        split::split_patch(PATCH)
    }

    #[test]
    fn config_defaults_to_the_local_server() {
        let config = Config::default();
        assert_eq!(config.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(config.model, None, "the server picks");
    }

    #[test]
    fn the_cache_key_covers_what_shapes_a_split() {
        let base = Config {
            model: Some("m".into()),
            ..Config::default()
        };
        let key = split_key(&base, PATCH);
        assert_ne!(key, split_key(&base, "another diff"));
        let changes: [fn(&mut Config); 5] = [
            |config| config.model = Some("n".into()),
            |config| config.base_url.push('x'),
            |config| config.max_input += 1,
            |config| config.plan_tokens += 1,
            |config| config.summary_tokens += 1,
        ];
        for change in changes {
            let mut config = base.clone();
            change(&mut config);
            assert_ne!(key, split_key(&config, PATCH));
        }
        // How the requests are made does not change what is asked.
        let same = Config {
            api_key: "secret".into(),
            concurrency: 4,
            graph_tokens: 1,
            ..base
        };
        assert_eq!(key, split_key(&same, PATCH));
    }

    #[test]
    fn the_graph_key_covers_what_shapes_a_graph() {
        let base = Config::default();
        let key = flow_key(&base, PATCH);
        assert_ne!(key, split_key(&base, PATCH));
        assert_ne!(key, flow_key(&base, "another diff"));
        let changes: [fn(&mut Config); 4] = [
            |config| config.model = Some("n".into()),
            |config| config.base_url.push('x'),
            |config| config.max_input += 1,
            |config| config.graph_tokens += 1,
        ];
        for change in changes {
            let mut config = base.clone();
            change(&mut config);
            assert_ne!(key, flow_key(&config, PATCH));
        }
        let same = Config {
            api_key: "secret".into(),
            plan_tokens: 1,
            ..base
        };
        assert_eq!(key, flow_key(&same, PATCH));
    }

    /// A client whose server refuses connections: only the cache can answer.
    #[cfg(feature = "rig")]
    fn unreachable() -> Client {
        Client::new(Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: Some("m".into()),
            ..Config::default()
        })
        .unwrap()
    }

    #[cfg(feature = "rig")]
    #[tokio::test]
    async fn a_cached_graph_needs_no_model_unless_unusable_or_fresh() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::at(root.path().to_path_buf());
        let client = unreachable();
        let key = flow_key(&client.config, PATCH);
        let node = |id: &str| FlowNode {
            id: id.into(),
            label: id.into(),
            kind: None,
        };
        let mut flow = Flow {
            summary: "Flows".into(),
            nodes: vec![node("a"), node("b")],
            edges: vec![FlowEdge {
                from: "a".into(),
                to: "b".into(),
                label: "x".into(),
                note: None,
                hunks: vec!["1.1".into()],
            }],
        };
        cache.store(&key, &flow);
        let ask = |fresh| recall_flow(&client, &cache, fresh);
        let (loaded, cached) = ask(false).await.unwrap();
        assert!(cached);
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&flow).unwrap()
        );
        assert!(ask(true).await.is_err());

        flow.nodes.pop();
        cache.store(&key, &flow);
        assert!(ask(false).await.is_err());
    }

    #[cfg(feature = "rig")]
    async fn recall_flow(
        client: &Client,
        cache: &Cache,
        fresh: bool,
    ) -> Result<(Flow, bool), AiError> {
        flow_cached(client, &patches(), PATCH, Some(cache.clone()), fresh).await
    }

    #[cfg(feature = "rig")]
    #[tokio::test]
    async fn a_cached_split_needs_no_model_unless_unusable_or_fresh() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::at(root.path().to_path_buf());
        let client = Arc::new(unreachable());
        let key = split_key(&client.config, PATCH);
        let split_of = |hunks: Vec<(usize, usize)>| Analysis {
            summary: "Whole".into(),
            steps: vec![Step {
                plan: split::StepPlan {
                    title: "Step".into(),
                    hunks,
                },
                summary: "Does it".into(),
                rationale: "Because".into(),
                risks: vec!["Risky".into()],
                added: 2,
                removed: 2,
            }],
            verification: Verification::default(),
            summarized: true,
        };
        let ask = |fresh| {
            analyze_cached(
                Arc::clone(&client),
                Arc::new(patches()),
                PATCH.to_string(),
                Some(cache.clone()),
                fresh,
            )
        };
        let saved = split_of(vec![(0, 0), (1, 0)]);
        cache.store(&key, &saved);
        let (loaded, cached) = ask(false).await.unwrap();
        assert!(cached);
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&saved).unwrap()
        );
        assert!(ask(true).await.is_err());

        // Missing, out of range and repeated hunks.
        for hunks in [
            vec![(0, 0)],
            vec![(0, 0), (3, 0)],
            vec![(0, 0), (0, 0), (1, 0)],
        ] {
            cache.store(&key, &split_of(hunks));
            assert!(ask(false).await.is_err());
        }
    }

    #[test]
    fn plan_prompt_lists_every_id() {
        let patches = patches();
        let prompt = prompt_for_plan(&patches, PATCH, 1_000_000);
        assert!(prompt.contains("1.1"));
        assert!(prompt.contains("2.1"));
        assert!(prompt.contains("fn main()"));
        // The whole diff fits, so it is sent verbatim.
        assert!(prompt.contains(PATCH));
    }

    #[test]
    fn big_diffs_fall_back_to_a_digest() {
        let patches = patches();
        let prompt = prompt_for_plan(&patches, PATCH, 10);
        assert!(prompt.contains("abridged"));
        assert!(!prompt.contains("index 1111111"));
        // The id list is still complete.
        assert!(prompt.contains("1.1"));
        assert!(prompt.contains("2.1"));
    }

    #[test]
    fn digest_covers_every_hunk() {
        let text = digest(&patches());
        assert_eq!(
            text.matches("1.1 ").count() + text.matches("2.1 ").count(),
            2
        );
    }

    #[test]
    fn step_text_is_the_union_of_its_hunks() {
        let patches = patches();
        let plan = split::StepPlan {
            title: "Docs".into(),
            hunks: vec![(1, 0)],
        };
        let text = step_text(&patches, &plan);
        assert!(text.starts_with("diff --git a/README.md"));
        assert!(text.contains("+new"));
        assert!(!text.contains("fn main"));
    }

    #[test]
    fn bare_ids_and_the_generic_vendor_reach_the_endpoint() {
        assert!(matches!(
            target("Qwen4-35B-A3B").unwrap(),
            Target::Generic(id) if id == "Qwen4-35B-A3B"
        ));
        assert!(matches!(
            target(" generic/qwen3 ").unwrap(),
            Target::Generic(id) if id == "qwen3"
        ));
    }

    #[test]
    fn known_vendors_reach_the_catalog() {
        // A model the catalog does not list still connects on a known vendor.
        assert!(matches!(
            target("ollama/not-in-the-catalog").unwrap(),
            Target::Catalog(reference) if reference == "ollama/not-in-the-catalog"
        ));
    }

    #[test]
    fn broken_references_are_rejected_with_a_reason() {
        assert!(target("").is_err());
        assert!(target("/model").is_err());
        assert!(target("vendor/").is_err());
        assert!(target("generic/").is_err());
    }

    #[cfg(feature = "rig")]
    #[test]
    fn rig_rejects_unknown_providers() {
        let unknown = target("bogus/model").unwrap_err();
        assert!(unknown.contains("bogus"), "{unknown}");
        let bridge_only = target("claude-code/claude-x").unwrap_err();
        assert!(
            bridge_only.contains("unknown model vendor"),
            "{bridge_only}"
        );
    }

    #[cfg(feature = "rig")]
    #[test]
    fn catalog_models_lists_every_reference_sorted() {
        let all = catalog_models(None).unwrap();
        assert!(all.len() > 50, "the built-in catalog should be populated");
        let mut sorted = all.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(all, sorted);
        assert!(all.iter().all(|reference| reference.contains('/')));
    }

    #[cfg(feature = "rig")]
    #[test]
    fn catalog_models_filters_by_vendor_case_insensitively() {
        let anthropic = catalog_models(Some("Anthropic")).unwrap();
        assert!(!anthropic.is_empty());
        assert!(
            anthropic
                .iter()
                .all(|reference| reference.starts_with("anthropic/"))
        );
        assert!(catalog_models(Some("no-such-vendor")).unwrap().is_empty());
    }

    #[cfg(not(feature = "rig"))]
    #[test]
    fn disabled_rig_routes_report_the_missing_feature() {
        for model in ["local-model", "generic/local-model", "anthropic/claude-x"] {
            let config = Config {
                model: Some(model.into()),
                ..Config::default()
            };
            let error = Client::new(config).unwrap_err().to_string();
            assert!(error.contains("--features rig"), "{error}");
        }
    }

    #[cfg(feature = "rig")]
    #[test]
    fn the_client_builds_without_touching_the_network() {
        // Generic: a handle to base_url, nothing sent.
        let config = Config {
            model: Some(String::from("local-model")),
            ..Config::default()
        };
        Client::new(config).unwrap();
        // Catalog: an explicit key stands in for the environment; connecting
        // resolves configuration only.
        let config = Config {
            model: Some(String::from("anthropic/claude-x")),
            api_key: String::from("sk-not-real"),
            ..Config::default()
        };
        Client::new(config).unwrap();
    }

    #[cfg(feature = "rig")]
    #[test]
    fn the_first_listed_chat_model_is_the_default() {
        let list = serde_json::json!({"data": [
            {"id": "embedder", "capabilities": {"chat": false}},
            {"id": "first"},
            {"id": "second", "capabilities": {"chat": true}},
        ]});
        assert_eq!(first_chat_model(&list), Some("first"));
        assert_eq!(first_chat_model(&serde_json::json!({"data": []})), None);
        assert_eq!(first_chat_model(&serde_json::json!({})), None);
    }

    #[cfg(feature = "rig")]
    #[tokio::test]
    async fn an_unset_model_is_asked_of_the_server() {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let head: Vec<String> = BufReader::new(&stream)
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .collect();
            let body = r#"{"data":[{"id":"org/model"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            head
        });
        let client = Client::connect(Config {
            base_url,
            api_key: "secret".into(),
            ..Config::default()
        })
        .await
        .unwrap();
        // The slash is part of the id, not a vendor.
        let model = client.config.model.unwrap();
        assert!(matches!(target(&model), Ok(Target::Generic(id)) if id == "org/model"));
        let head = server.join().unwrap();
        assert!(head[0].starts_with("GET /v1/models "), "{}", head[0]);
        assert!(
            head.iter()
                .any(|line| line.eq_ignore_ascii_case("authorization: bearer secret"))
        );
    }

    #[cfg(feature = "rig")]
    #[test]
    fn the_client_rejects_an_unknown_vendor_at_construction() {
        let config = Config {
            model: Some(String::from("bogus/model")),
            ..Config::default()
        };
        let error = Client::new(config).unwrap_err().to_string();
        assert!(error.contains("bogus"), "{error}");
    }

    /// Exercises the real endpoint. Run with:
    /// `cargo test live_plan -- --ignored --nocapture`
    #[cfg(feature = "rig")]
    #[test]
    #[ignore = "talks to the configured model server"]
    fn live_plan() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let patches = Arc::new(patches());
        let client = Arc::new(
            runtime
                .block_on(Client::connect(Config::default()))
                .unwrap(),
        );
        let analysis = runtime
            .block_on(analyze(client.clone(), patches.clone(), PATCH.to_string()))
            .expect("the model should produce a plan");
        println!("{}", analysis.verification.label());
        for step in &analysis.steps {
            println!("· {}: {}", step.title(), step.summary);
        }
        assert!(analysis.verification.is_complete());
        assert_eq!(analysis.verification.total, 2);
    }

    fn flow_of(nodes: &[&str], edges: &[(&str, &str, &[&str])]) -> Flow {
        Flow {
            summary: "  flows  ".into(),
            nodes: nodes
                .iter()
                .map(|id| FlowNode {
                    id: id.to_string(),
                    label: String::new(),
                    kind: None,
                })
                .collect(),
            edges: edges
                .iter()
                .map(|(from, to, hunks)| FlowEdge {
                    from: from.to_string(),
                    to: to.to_string(),
                    label: " data ".into(),
                    note: Some("  ".into()),
                    hunks: hunks.iter().map(|id| id.to_string()).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn flow_prompt_carries_the_diff_and_its_ids() {
        let patches = patches();
        let prompt = prompt_for_flow(&patches, PATCH, 1_000_000);
        assert!(prompt.contains(PATCH));
        assert!(prompt.contains("1.1  src/main.rs"));
        assert!(prompt.contains("2.1  README.md"));
        assert!(!prompt.contains("exactly one step"));
    }

    #[test]
    fn clean_flow_keeps_only_what_can_be_drawn() {
        let flow = flow_of(
            &["a", "b", "a", " c ", "lonely"],
            &[
                ("a", "b", &["1.1", "9.9", "1.1"]),
                ("a", "ghost", &["2.1"]),
                ("b", "c", &[]),
            ],
        );
        let clean = clean_flow(flow, &patches()).unwrap();
        assert_eq!(clean.summary, "flows");
        let ids: Vec<&str> = clean.nodes.iter().map(|node| node.id.as_str()).collect();
        assert_eq!(
            ids,
            ["a", "b", "c"],
            "deduplicated, trimmed, unconnected dropped"
        );
        assert_eq!(
            clean.nodes[0].label, "a",
            "an empty label falls back to the id"
        );
        assert_eq!(clean.edges.len(), 2, "the edge to an unknown node is gone");
        assert_eq!(clean.edges[0].hunks, ["1.1"]);
        assert_eq!(clean.edges[0].label, "data");
        assert_eq!(clean.edges[0].note, None);
    }

    #[test]
    fn a_flow_with_no_usable_edges_is_empty() {
        let flow = flow_of(&["a"], &[("a", "nowhere", &["1.1"])]);
        assert!(matches!(clean_flow(flow, &patches()), Err(AiError::Empty)));
    }

    /// Exercises the real endpoint and prints the graph and its Mermaid. Run with:
    /// `cargo test live_flow -- --ignored --nocapture`
    #[cfg(feature = "rig")]
    #[test]
    #[ignore = "talks to the configured model server"]
    fn live_flow() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let patches = patches();
        let client = runtime
            .block_on(Client::connect(Config::default()))
            .unwrap();
        let flow = runtime
            .block_on(client.flow(&patches, PATCH))
            .expect("the model should draw a flow");
        let graph = crate::graph::Graph::new(flow, &patches);
        println!("{}\n", graph.drawing.text());
        for edge in 0..graph.flow.edges.len() {
            println!("{}", graph.edge_line(edge));
        }
        println!("\n{}", graph.mermaid());
        assert!(!graph.flow.edges.is_empty());
    }
}
