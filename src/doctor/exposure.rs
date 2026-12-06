//! EXPOSURE — what an app exposes, and to whom.
//!
//! A photograph's exposure is set by its aperture and its shutter. An app's is
//! set by the same two things ALBEDO already derives: what it lets out (APERTURE,
//! the hosts it reaches) and what it lets in (the pages, actions, webhooks and
//! live lanes a caller reaches, priced by SHUTTER). This module states the
//! product of the two as one document: who can open each page, which rows it
//! reads and which fields of them reach the browser, who can run each action and
//! what it writes, what runs in the background and for whom, and what leaves the
//! server.
//!
//! ## Why it is a file in the repository, not only a report
//!
//! [`super::matrix`] answers "who can read what" for someone who thinks to ask.
//! EXPOSURE answers it for someone who did not. `albedo exposure --write` commits
//! the derivation as `EXPOSURE.md`; `albedo exposure --check` fails CI when the
//! source no longer derives the committed text. A change that widens who can read
//! a collection arrives with a diff of *that sentence*, readable by a reviewer who
//! never opens the code.
//!
//! ## Why promises exist
//!
//! A gate that fails on every change gets rubber-stamped — snapshot tests taught
//! everyone to type `-u` without reading. So `--check` only asks *is the file
//! current*, and the judgement lives in **promises**: sentences the app's owner
//! writes under `exposure.never` (`"anyone reads payments"`). A promise fails the
//! build only when the derivation contradicts it, and a promise the derivation
//! cannot *prove* fails too. People write the invariants; agents write the code;
//! the compiler checks one against the other.
//!
//! ## The rule it inherits from doctor
//!
//! Every line is derived from the build; nothing here is maintained by hand.
//! Where the derivation cannot see — a call it cannot follow, a collection name
//! computed at run time, code inside an npm package — the line says so instead
//! of leaving it out. An audit document that understates is worse than one that
//! is incomplete and says where.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use swc_ecma_ast::{
    CallExpr, Callee, Decl, Expr, Ident, MemberExpr, MemberProp, Pat, PropName, Stmt, VarDeclarator,
};
use swc_ecma_visit::{Visit, VisitWith};

use super::matrix::{ReachKey, ReadSubject};
use crate::forge::skeleton::EditRule;
use crate::manifest::schema::{
    HtmlShell, PartitionKeySource, RouteAuth, RouteManifest, SourceArgSpec,
};
use crate::runtime::eval::expr::ParsedModule;
use crate::runtime::eval::ParamBinding;

/// The file `--write` produces and `--check` compares against.
pub const EXPOSURE_FILE: &str = "EXPOSURE.md";

/// How deep a chain of helper calls is followed before the rest is named
/// instead. Real apps sit at two or three; the bound exists for cycles the
/// visited set misses and for pathological generated code.
const MAX_HELPER_DEPTH: usize = 12;

// ── Who ──────────────────────────────────────────────────────────────────────

/// Who a gate admits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Audience {
    /// Anyone, signed in or not.
    Anyone,
    /// Any signed-in user.
    SignedIn,
    /// A signed-in user holding at least one of these roles.
    AnyRole {
        /// Sorted, never empty.
        roles: Vec<String>,
    },
}

impl Audience {
    fn from_route(auth: &RouteAuth) -> Self {
        match auth {
            RouteAuth::Public => Self::Anyone,
            RouteAuth::Required => Self::SignedIn,
            RouteAuth::Roles(roles) => Self::AnyRole {
                roles: roles.clone(),
            },
        }
    }

    fn phrase(&self) -> String {
        match self {
            Self::Anyone => "anyone".to_string(),
            Self::SignedIn => "signed-in users".to_string(),
            Self::AnyRole { roles } => {
                let names: Vec<String> = roles.iter().map(|role| format!("`{role}`")).collect();
                let role_word = if roles.len() == 1 { "role" } else { "roles" };
                format!("users with the {} {role_word}", names.join(" or "))
            }
        }
    }

    /// Whether this audience lets `who` through.
    fn admits(&self, who: &Who) -> bool {
        match (self, who) {
            (Self::Anyone, _) | (Self::SignedIn, Who::SignedIn | Who::Role(_)) => true,
            (Self::AnyRole { roles }, Who::Role(role)) => roles.contains(role),
            _ => false,
        }
    }
}

/// One member of a promise's audience: the caller a promise is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "role", rename_all = "snake_case")]
pub enum Who {
    /// A visitor who is not signed in.
    Anonymous,
    /// A signed-in user holding no role.
    SignedIn,
    /// A signed-in user holding this role and no other.
    Role(String),
}

impl Who {
    const fn is_signed_in(&self) -> bool {
        !matches!(self, Self::Anonymous)
    }
}

/// Who may run an action: **every** gate in the list must admit the caller.
///
/// The action door refuses a caller that *any* declaring gated route refuses
/// (`handlers/action.rs` folds the gates), so the effective gate is the
/// conjunction. Empty means nothing gates it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Gate(pub Vec<Audience>);

impl Gate {
    fn from_routes<'a>(auths: impl IntoIterator<Item = &'a RouteAuth>) -> Self {
        let mut gates: BTreeSet<Audience> = auths
            .into_iter()
            .filter(|auth| !auth.allows_anonymous())
            .map(Audience::from_route)
            .collect();
        // A role gate already requires a session; "signed in" adds nothing to it.
        if gates
            .iter()
            .any(|gate| matches!(gate, Audience::AnyRole { .. }))
        {
            gates.remove(&Audience::SignedIn);
        }
        Self(gates.into_iter().collect())
    }

    /// Whether anonymous callers get through.
    #[must_use]
    pub const fn admits_anyone(&self) -> bool {
        self.0.is_empty()
    }

    fn admits(&self, who: &Who) -> bool {
        self.0.iter().all(|gate| gate.admits(who))
    }

    fn phrase(&self) -> String {
        if self.0.is_empty() {
            return Audience::Anyone.phrase();
        }
        self.0
            .iter()
            .map(Audience::phrase)
            .collect::<Vec<_>>()
            .join(", and also ")
    }
}

// ── Pages ────────────────────────────────────────────────────────────────────

/// One read a page performs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct PageRead {
    /// The component-local name the read is bound to.
    pub binding: String,
    /// What is read.
    pub subject: ReadSubject,
    /// What selects the rows.
    pub key: ReachKey,
    /// The fields the page receives. `None`: every field — the compiler could
    /// not prove the page reads fewer.
    pub columns: Option<Vec<String>>,
}

/// One page and everything a request for it reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageExposure {
    /// The route pattern.
    pub route: String,
    /// Who may open it.
    pub audience: Audience,
    /// What it reads, in a stable order.
    pub reads: Vec<PageRead>,
    /// Components that ship their own JavaScript to the browser (Tier C).
    pub islands: Vec<String>,
    /// ALBEDO's own scripts the page's HTML loads, by file name, read off the
    /// built shell — so the document says what the browser downloads, not what
    /// the tier report would like it to.
    pub runtime: Vec<String>,
    /// Actions its route file declares.
    pub actions: Vec<String>,
}

// ── Writes and effects ───────────────────────────────────────────────────────

/// A durable write an action or job records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteOp {
    /// `append(collection, row)`.
    Append,
    /// `update(collection, id, patch)`.
    Update,
    /// `remove(collection, id)`.
    Remove,
}

impl WriteOp {
    const fn verb(self) -> &'static str {
        match self {
            Self::Append => "appends to",
            Self::Update => "updates",
            Self::Remove => "removes from",
        }
    }

    const fn changes_rows(self) -> bool {
        matches!(self, Self::Update | Self::Remove)
    }
}

/// What an ambient name does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ambient {
    Write(WriteOp),
    SendEmail,
    Enqueue,
    Fetch,
    Broadcast,
}

impl Ambient {
    fn from_export(name: &str) -> Option<Self> {
        Some(match name {
            "append" => Self::Write(WriteOp::Append),
            "update" => Self::Write(WriteOp::Update),
            "remove" => Self::Write(WriteOp::Remove),
            "sendEmail" => Self::SendEmail,
            "enqueue" => Self::Enqueue,
            "fetch" => Self::Fetch,
            "broadcast" => Self::Broadcast,
            _ => return None,
        })
    }
}

/// One write, by operation and collection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Write {
    /// What kind of write.
    pub op: WriteOp,
    /// The `forge` block key it names.
    pub collection: String,
    /// The job that makes it, when an action reaches it by `enqueue`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_job: Option<String>,
}

/// Something an action or job does besides writing rows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Effect {
    /// `sendEmail(…)`.
    SendsEmail,
    /// `enqueue(…)`: a background job runs later, for this caller.
    QueuesJob {
        /// The job, when its name is a literal.
        job: Option<String>,
    },
    /// `fetch(…)`: an outbound request.
    CallsNetwork,
    /// `broadcast(topic, …)`.
    Broadcasts {
        /// The topic, when it is a literal.
        topic: Option<String>,
    },
}

impl Effect {
    fn phrase(&self) -> String {
        match self {
            Self::SendsEmail => "sends email".to_string(),
            Self::QueuesJob { job: Some(job) } => format!("queues job `{job}`"),
            Self::QueuesJob { job: None } => "queues a job named at run time".to_string(),
            Self::CallsNetwork => "calls the network".to_string(),
            Self::Broadcasts { topic: Some(topic) } => format!("broadcasts to `{topic}`"),
            Self::Broadcasts { topic: None } => "broadcasts to a computed topic".to_string(),
        }
    }
}

/// A call the derivation could not follow.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Unfollowed {
    /// The name the call is rooted at: `db` for `db.save(…)`.
    pub call: String,
    /// The job it occurs in, when an action reaches it through `enqueue`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_job: Option<String>,
    /// The npm package the call goes into, when that is why it is unread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

impl Unfollowed {
    fn named(call: &str, package: Option<&str>) -> Self {
        Self {
            call: call.to_string(),
            in_job: None,
            package: package.map(str::to_string),
        }
    }

    fn phrase(&self) -> String {
        let call = self.package.as_ref().map_or_else(
            || format!("`{}`", self.call),
            |package| format!("`{}` (package `{package}`, not read)", self.call),
        );
        self.in_job
            .as_ref()
            .map_or_else(|| call.clone(), |job| format!("{call} in job `{job}`"))
    }
}

/// What reading a body — and every project function it calls — established.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WriteFootprint {
    /// Writes named by a literal collection, in the body or in a helper it
    /// calls, or in a job it enqueues.
    pub writes: Vec<Write>,
    /// Calls the derivation could not follow (a namespace import, `globalThis`,
    /// a value built at run time, a helper past the depth bound). Anything they
    /// write is **not** in `writes`.
    pub through: Vec<Unfollowed>,
    /// Writes whose collection could not be read, by reason.
    pub opaque: Vec<String>,
    /// Everything else the body does that leaves the request.
    pub effects: Vec<Effect>,
}

impl WriteFootprint {
    /// Whether `writes` is the whole story.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.through.is_empty() && self.opaque.is_empty()
    }

    fn absorb(&mut self, other: Self) {
        self.writes.extend(other.writes);
        self.through.extend(other.through);
        self.opaque.extend(other.opaque);
        self.effects.extend(other.effects);
    }

    fn normalize(&mut self) {
        self.writes.sort();
        self.writes.dedup();
        self.through.sort();
        self.through.dedup();
        self.opaque.sort();
        self.opaque.dedup();
        self.effects.sort();
        self.effects.dedup();
    }
}

/// One action, who can run it, and what it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActionExposure {
    /// `export const NAME = action(…)`.
    pub name: String,
    /// The module that declares it, relative to the app's root.
    pub module: String,
    /// Routes that render the module declaring it — its route file, a layout
    /// above it, or a component it renders — and whose gate therefore applies.
    pub declared_on: Vec<String>,
    /// Routes that render the declaring module (its import graph reaches it),
    /// whether or not their gate applies.
    pub rendered_on: Vec<String>,
    /// Who may run it.
    pub gate: Gate,
    /// What it writes and does, including jobs it enqueues.
    pub footprint: WriteFootprint,
    /// A named `action(…)`, or the inline `on*` handlers of one component.
    pub kind: ActionKind,
}

/// What an [`ActionExposure`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// `export const NAME = action(…)`.
    Named,
    /// A component's inline `on*` handlers, reported together: their footprint
    /// is the component's whole body, which is everything any of them can
    /// reach — a handler bound as `onClick={save}` runs a closure the body
    /// declares, so reading the handler alone would miss it.
    Handlers,
}

/// What starts a job.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    /// A schedule, as written (`@daily`, `0 3 * * *`).
    Schedule {
        /// The schedule string.
        schedule: String,
        /// Whether a scheduled run fans out into one run per user.
        per_user: bool,
    },
    /// An action that enqueues it by name.
    Action {
        /// The action.
        action: String,
    },
    /// A webhook delivery.
    Webhook {
        /// The `webhooks` block key.
        webhook: String,
    },
    /// Another job that enqueues it by name.
    Job {
        /// The job.
        job: String,
    },
}

/// Whose authority a job's run carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunsFor {
    /// A scheduled fan-out: one run per user, each as that user.
    EachUser,
    /// A scheduled run without fan-out, or a webhook without a principal: nobody.
    Nobody,
    /// The caller of the action that queued it.
    Caller,
    /// The user a webhook's payload names.
    PayloadUser,
}

impl RunsFor {
    const fn phrase(self) -> &'static str {
        match self {
            Self::EachUser => "each user, one run apiece",
            Self::Nobody => "nobody",
            Self::Caller => "the caller who queued it",
            Self::PayloadUser => "the user the payload names",
        }
    }
}

/// One background job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobExposure {
    /// The export name.
    pub name: String,
    /// What starts it.
    pub triggers: Vec<Trigger>,
    /// Whose authority its runs carry — through every chain of jobs that
    /// enqueue it, so a job a scheduled fan-out queues still runs for each user.
    pub runs_for: Vec<RunsFor>,
    /// What it writes and does.
    pub footprint: WriteFootprint,
}

/// One inbound webhook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebhookExposure {
    /// The `webhooks` block key.
    pub name: String,
    /// The path it listens on.
    pub path: String,
    /// The signature scheme a delivery must pass.
    pub signature: String,
    /// The job each delivery queues.
    pub job: String,
    /// Where in the payload the principal the job runs for is named.
    pub principal: Option<String>,
}

// ── Data ─────────────────────────────────────────────────────────────────────

/// One page that reads a collection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct CollectionReader {
    /// The page.
    pub route: String,
    /// Who may open it.
    pub audience: Audience,
    /// What selects the rows.
    pub key: ReachKey,
}

/// One declared collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CollectionExposure {
    /// The `forge` block key.
    pub name: String,
    /// The declared partition column.
    pub partition_by: Option<String>,
    /// Rows belong to the signed-in user who wrote them: some page reads the
    /// collection by `user.id`, so the server fills the owner in on append and
    /// refuses an anonymous write.
    pub owned: bool,
    /// Who may change a row once it exists.
    pub edit: EditRule,
    /// Pages that read it.
    pub readers: Vec<CollectionReader>,
    /// Actions and jobs whose footprint appends to it.
    pub appended_by: Vec<String>,
    /// Actions and jobs whose footprint updates or removes its rows.
    pub changed_by: Vec<String>,
}

/// What leaves the server, other than pages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Outward {
    /// Declared sources: `(name, host)`.
    pub sources: Vec<(String, String)>,
    /// Sign-in providers.
    pub sign_in: Vec<String>,
    /// Declared roles.
    pub roles: Vec<String>,
    /// The email provider, when one is declared.
    pub email: Option<String>,
    /// Upload buckets: `(name, who may upload and read back, and what)`.
    pub uploads: Vec<(String, String)>,
    /// The middleware module, when the app has one.
    pub middleware: Option<String>,
}

// ── Promises ─────────────────────────────────────────────────────────────────

/// The `exposure` block in `albedo.config.ts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExposureDecl {
    /// Sentences the app promises are never true, e.g. `"anyone reads payments"`.
    #[serde(default)]
    pub never: Vec<String>,
}

/// What a promise is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Deed {
    /// Reads any row of a collection.
    Reads,
    /// Reads rows other people wrote — every row, or rows chosen by naming a
    /// value in the URL.
    ReadsEveryRow,
    /// Appends to a collection.
    AddsTo,
    /// Updates or removes rows of a collection.
    Changes,
    /// Appends, updates or removes.
    Writes,
    /// Runs an action.
    Runs,
}

/// One `exposure.never` sentence, parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Promise {
    /// The sentence as written.
    pub text: String,
    /// Who it is about.
    pub who: Who,
    /// What they never do.
    pub deed: Deed,
    /// The collection or action named.
    pub object: String,
}

/// The accepted forms, for an error that can be acted on without the docs.
const PROMISE_FORMS: &str = "write `<who> <does> <name>`, where <who> is `anyone`, `signed-in \
     users` or `role <name>`, and <does> is `reads`, `reads every row of`, `adds to`, \
     `changes`, `writes` or `runs` — e.g. \"anyone reads payments\", \"signed-in users read \
     every row of notes\", \"anyone runs refund\"";

impl Promise {
    /// Parse one sentence.
    ///
    /// # Errors
    /// Names what could not be read and lists the accepted forms.
    pub fn parse(text: &str) -> Result<Self, String> {
        // Names keep their case — collections, actions and roles are
        // case-sensitive — and only the grammar's own words are compared
        // case-insensitively.
        let original: Vec<&str> = text
            .split_whitespace()
            .map(|word| word.trim_matches('`'))
            .collect();
        let words: Vec<String> = original.iter().map(|word| word.to_lowercase()).collect();
        let refuse = || format!("cannot read the promise \"{text}\": {PROMISE_FORMS}");

        let (who, at) = match words.as_slice() {
            [first, ..] if first == "anyone" => (Who::Anonymous, 1),
            [first, second, ..] if first == "signed-in" && second == "users" => (Who::SignedIn, 2),
            [first, ..] if first == "signed-in" => (Who::SignedIn, 1),
            [first, _, ..] if first == "role" => (
                Who::Role(original.get(1).copied().unwrap_or_default().to_string()),
                2,
            ),
            _ => return Err(refuse()),
        };

        let deed = match words.get(at..).unwrap_or_default() {
            [verb, every, row, of, _]
                if is_verb(verb, "read") && every == "every" && row == "row" && of == "of" =>
            {
                Deed::ReadsEveryRow
            }
            [verb, to, _] if is_verb(verb, "add") && to == "to" => Deed::AddsTo,
            [verb, _] if is_verb(verb, "read") => Deed::Reads,
            [verb, _] if is_verb(verb, "change") => Deed::Changes,
            [verb, _] if is_verb(verb, "write") => Deed::Writes,
            [verb, _] if is_verb(verb, "run") => Deed::Runs,
            _ => return Err(refuse()),
        };
        let object = original.last().ok_or_else(refuse)?.to_string();

        Ok(Self {
            text: text.split_whitespace().collect::<Vec<_>>().join(" "),
            who,
            deed,
            object,
        })
    }
}

/// `reads` / `read`, `adds` / `add` — the singular for "signed-in users read".
fn is_verb(word: &str, stem: &str) -> bool {
    word == stem || word.strip_suffix('s') == Some(stem)
}

/// Whether the derivation shows a promise holding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "because", rename_all = "snake_case")]
pub enum Verdict {
    /// Nothing in the derivation does what the promise forbids.
    Holds,
    /// Something does, named.
    Broken(Vec<String>),
    /// Nothing provably does, but something the derivation cannot see might.
    /// Treated as broken: a promise is kept only by proof.
    Unproven(Vec<String>),
}

/// One promise and its verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromiseResult {
    /// The promise.
    pub promise: Promise,
    /// The verdict.
    pub verdict: Verdict,
}

impl PromiseResult {
    /// Whether the build may pass.
    #[must_use]
    pub const fn kept(&self) -> bool {
        matches!(self.verdict, Verdict::Holds)
    }
}

// ── Notices ──────────────────────────────────────────────────────────────────

/// Something a reviewer should look at, derived rather than configured.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    /// An action no page renders where the build can see it, so no page's
    /// `auth` gates it.
    UngatedAction {
        /// The action.
        action: String,
        /// Where it is declared.
        module: String,
        /// Gated pages that render it anyway, with who they admit.
        gated_renderers: Vec<(String, Audience)>,
    },
    /// A gated page reads a whole collection: every user it admits reads
    /// every row, whoever wrote it.
    WholeCollectionBehindGate {
        /// The page.
        route: String,
        /// The collection.
        collection: String,
        /// Who the page admits.
        audience: Audience,
    },
    /// Rows selected by a route parameter: the URL is the credential.
    SelectedByParameter {
        /// The page.
        route: String,
        /// What is read.
        subject: String,
        /// The parameter.
        param: String,
    },
    /// Any caller may change or remove any row.
    AnyoneEdits {
        /// The collection.
        collection: String,
    },
    /// An action or job writes a collection the app does not declare.
    UndeclaredCollection {
        /// The action or job.
        writer: String,
        /// The name it wrote.
        collection: String,
    },
    /// An action enqueues a job that is not declared.
    UndeclaredJob {
        /// The action.
        action: String,
        /// The job it names.
        job: String,
    },
}

impl Notice {
    fn sentence(&self) -> String {
        match self {
            Self::UngatedAction {
                action,
                module,
                gated_renderers,
            } => {
                if gated_renderers.is_empty() {
                    format!(
                        "`{action}` is declared in `{module}`, which no page renders, so no \
                         page's `auth` applies to it: **anyone can run it**."
                    )
                } else {
                    let pages: Vec<String> = gated_renderers
                        .iter()
                        .map(|(route, audience)| {
                            format!("`{route}` (open to {})", audience.phrase())
                        })
                        .collect();
                    format!(
                        "`{action}` is declared in `{module}`, which {} imports but does not \
                         render where the build can see it, so its `auth` does not cover \
                         `{action}`: **anyone can run it**, signed in or not. Render the \
                         component on that page, or declare the action in its route file.",
                        pages.join(", ")
                    )
                }
            }
            Self::WholeCollectionBehindGate {
                route,
                collection,
                audience,
            } => format!(
                "`{route}` admits {} and reads **every row** of `{collection}` — each of them \
                 sees what all the others wrote. If rows belong to people, read \
                 `{collection}.where({{ … : user.id }})`.",
                audience.phrase()
            ),
            Self::SelectedByParameter {
                route,
                subject,
                param,
            } => format!(
                "`{route}` selects `{subject}` rows by `params.{param}`: anyone who can name a \
                 value reads those rows. Right for an unguessable id, a leak for a sequential one."
            ),
            Self::AnyoneEdits { collection } => format!(
                "`{collection}` is `edit: \"anyone\"`: any caller, signed in or not, can change \
                 or remove any row."
            ),
            Self::UndeclaredCollection { writer, collection } => format!(
                "`{writer}` writes `{collection}`, which the `forge` block does not declare — \
                 the write is refused at run time."
            ),
            Self::UndeclaredJob { action, job } => format!(
                "`{action}` enqueues `{job}`, which `src/jobs.ts` does not declare — the enqueue \
                 is refused at run time."
            ),
        }
    }
}

// ── The document ─────────────────────────────────────────────────────────────

/// Everything this module derives, in one value. Serialized as `--json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Exposure {
    /// The app's promises and whether each holds.
    pub promises: Vec<PromiseResult>,
    /// One entry per page, in route order.
    pub pages: Vec<PageExposure>,
    /// One entry per action, in name order.
    pub actions: Vec<ActionExposure>,
    /// One entry per declared job, in name order.
    pub jobs: Vec<JobExposure>,
    /// One entry per declared webhook, in name order.
    pub webhooks: Vec<WebhookExposure>,
    /// One entry per declared collection, in name order.
    pub collections: Vec<CollectionExposure>,
    /// What leaves the server.
    pub outward: Outward,
    /// What a reviewer should look at.
    pub notices: Vec<Notice>,
}

/// The declarations the derivation reads beside the manifest.
pub struct Declarations<'a> {
    /// The `forge` block.
    pub forge: &'a BTreeMap<String, crate::forge::CollectionDecl>,
    /// The `sources` block.
    pub sources: &'a BTreeMap<String, crate::aperture::SourceDecl>,
    /// The `auth` block.
    pub auth: &'a crate::auth::AuthDeclaration,
    /// The `uploads` block.
    pub uploads: &'a BTreeMap<String, crate::upload::UploadDecl>,
    /// The `email` block.
    pub email: Option<&'a crate::email::EmailDecl>,
    /// The `webhooks` block.
    pub webhooks: &'a BTreeMap<String, crate::webhook::WebhookDecl>,
    /// `src/jobs.ts`, when the app has one.
    pub jobs: Option<&'a crate::jobs::JobsDecl>,
    /// The `exposure.never` promises, parsed.
    pub promises: &'a [Promise],
}

/// The app's modules and how they reach one another.
#[derive(Default)]
pub struct Project<'a> {
    /// Every parsed module, by spec relative to the app's root.
    pub modules: BTreeMap<&'a str, &'a ParsedModule>,
    /// For each module, each relative import source it writes, resolved to the
    /// module spec it names. Unresolvable sources are absent.
    pub imports: BTreeMap<String, BTreeMap<String, String>>,
    /// For each route pattern, the modules the route renders from directly:
    /// its route file, its layouts, its error and loading boundaries.
    pub route_modules: BTreeMap<String, Vec<String>>,
}

impl Project<'_> {
    /// Every module a route's own modules reach through relative imports.
    fn reachable_from(&self, roots: &[String]) -> BTreeSet<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = roots.to_vec();
        while let Some(spec) = stack.pop() {
            if !seen.insert(spec.clone()) {
                continue;
            }
            if let Some(targets) = self.imports.get(&spec) {
                stack.extend(targets.values().cloned());
            }
        }
        seen
    }
}

impl Exposure {
    /// Derive the document from a build's routes, the app's declarations and
    /// its parsed modules.
    pub fn derive<'a, R>(routes: R, decls: &Declarations<'_>, project: &Project<'_>) -> Self
    where
        R: IntoIterator<Item = (&'a String, &'a RouteManifest)>,
    {
        let mut routes: Vec<(&String, &RouteManifest)> = routes.into_iter().collect();
        routes.sort_by(|left, right| left.0.cmp(right.0));

        let pages: Vec<PageExposure> = routes
            .iter()
            .map(|(pattern, route)| derive_page(pattern, route))
            .collect();

        let scanner = Scanner { project };
        let job_footprints = derive_job_footprints(&scanner, decls.jobs);

        // Which routes declare each action, and under which gates.
        let mut declared_on: HashMap<&str, Vec<(&str, &RouteAuth)>> = HashMap::new();
        for (pattern, route) in &routes {
            for entry in &route.action_ids {
                declared_on
                    .entry(entry.name.as_str())
                    .or_default()
                    .push((pattern.as_str(), &route.auth));
            }
        }
        // Which modules each route renders.
        let reach: BTreeMap<&str, BTreeSet<String>> = project
            .route_modules
            .iter()
            .map(|(route, roots)| (route.as_str(), project.reachable_from(roots)))
            .collect();

        let mut actions: Vec<ActionExposure> = Vec::new();
        for (module_spec, module) in &project.modules {
            for declaration in &module.action_declarations {
                let owners = declared_on
                    .get(declaration.name.as_str())
                    .cloned()
                    .unwrap_or_default();
                let mut on: Vec<String> = owners
                    .iter()
                    .map(|(route, _)| (*route).to_string())
                    .collect();
                on.sort();
                on.dedup();
                let rendered_on: Vec<String> = reach
                    .iter()
                    .filter(|(_, modules)| modules.contains(*module_spec))
                    .map(|(route, _)| (*route).to_string())
                    .collect();

                let mut footprint = scanner.scan_handler(
                    module_spec,
                    module,
                    &declaration.params,
                    Body::from_handler(&declaration.body),
                );
                footprint.absorb(scanner.initializer_footprint(
                    module_spec,
                    module,
                    &declared_names(module),
                ));
                fold_enqueued_jobs(&mut footprint, &job_footprints);
                footprint.normalize();

                actions.push(ActionExposure {
                    name: declaration.name.clone(),
                    module: (*module_spec).to_string(),
                    declared_on: on,
                    rendered_on,
                    gate: Gate::from_routes(owners.iter().map(|(_, auth)| *auth)),
                    footprint,
                    kind: ActionKind::Named,
                });
            }
        }
        actions.extend(derive_handler_components(
            &routes,
            project,
            &reach,
            &scanner,
            &job_footprints,
        ));
        actions.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.module.cmp(&right.module))
        });

        let webhooks = derive_webhooks(decls.webhooks);
        let jobs = derive_jobs(decls.jobs, &job_footprints, &actions, &webhooks);
        let collections = derive_collections(&pages, &actions, &jobs, decls.forge);
        let outward = derive_outward(decls, project);
        let notices = derive_notices(&pages, &actions, &jobs, &collections, decls);

        let mut exposure = Self {
            promises: Vec::new(),
            pages,
            actions,
            jobs,
            webhooks,
            collections,
            outward,
            notices,
        };
        exposure.promises = decls
            .promises
            .iter()
            .map(|promise| PromiseResult {
                promise: promise.clone(),
                verdict: exposure.judge(promise),
            })
            .collect();
        exposure
    }

    /// Promises the derivation breaks or cannot prove.
    pub fn failed_promises(&self) -> impl Iterator<Item = &PromiseResult> {
        self.promises.iter().filter(|result| !result.kept())
    }

    fn collection(&self, name: &str) -> Option<&CollectionExposure> {
        self.collections.iter().find(|c| c.name == name)
    }

    fn judge(&self, promise: &Promise) -> Verdict {
        let name = promise.object.as_str();
        if promise.deed == Deed::Runs {
            return self.judge_runs(&promise.who, name);
        }
        let Some(collection) = self.collection(name) else {
            return Verdict::Broken(vec![format!(
                "no collection is named `{name}` — a promise about nothing would always hold"
            )]);
        };
        if matches!(promise.deed, Deed::Reads | Deed::ReadsEveryRow) {
            Self::judge_reads(&promise.who, promise.deed, collection)
        } else {
            self.judge_writes(&promise.who, promise.deed, collection)
        }
    }

    fn judge_runs(&self, who: &Who, name: &str) -> Verdict {
        let matching: Vec<&ActionExposure> =
            self.actions.iter().filter(|a| a.name == name).collect();
        if matching.is_empty() {
            return Verdict::Broken(vec![format!(
                "no action is named `{name}` — a promise about nothing would always hold"
            )]);
        }
        let broken: Vec<String> = matching
            .iter()
            .filter(|action| action.gate.admits(who))
            .map(|action| format!("`{name}` can be run by {}", action.gate.phrase()))
            .collect();
        verdict(broken, Vec::new())
    }

    fn judge_reads(who: &Who, deed: Deed, collection: &CollectionExposure) -> Verdict {
        let mut broken = Vec::new();
        {
            for reader in &collection.readers {
                if !reader.audience.admits(who) {
                    continue;
                }
                let route = &reader.route;
                match (&reader.key, deed) {
                    (ReachKey::Everyone, _) => broken.push(format!(
                        "`{route}` is open to {} and reads every row",
                        reader.audience.phrase()
                    )),
                    (ReachKey::Param { param }, _) => broken.push(format!(
                        "`{route}` is open to {} and reads the rows of any `{param}` named in \
                         the URL",
                        reader.audience.phrase()
                    )),
                    (ReachKey::Principal, Deed::Reads) if who.is_signed_in() => broken.push(
                        format!("`{route}` shows each signed-in user their own rows"),
                    ),
                    (ReachKey::Principal, _) => {}
                }
            }
        }
        verdict(broken, Vec::new())
    }

    /// A write deed. Actions and jobs both write; a job's writes are made by
    /// whoever can start it, which `fold_enqueued_jobs` already put on the
    /// action that enqueues it. Scheduled and webhook-started jobs are not
    /// something a caller does, so they are not counted against `who` here.
    fn judge_writes(&self, who: &Who, deed: Deed, collection: &CollectionExposure) -> Verdict {
        let name = collection.name.as_str();
        let mut broken = Vec::new();
        let mut unproven = Vec::new();
        for action in &self.actions {
            if !action.gate.admits(who) {
                continue;
            }
            for write in &action.footprint.writes {
                if write.collection != name {
                    continue;
                }
                let counts = match (deed, write.op) {
                    (Deed::AddsTo | Deed::Writes, WriteOp::Append) => {
                        !collection.owned || who.is_signed_in()
                    }
                    (Deed::Changes | Deed::Writes, op) if op.changes_rows() => {
                        collection.edit == EditRule::Anyone || who.is_signed_in()
                    }
                    _ => false,
                };
                if counts {
                    let via = write
                        .via_job
                        .as_ref()
                        .map(|job| format!(" (through job `{job}`)"))
                        .unwrap_or_default();
                    broken.push(format!(
                        "`{}`, which {} can run, {} `{name}`{via}",
                        action.name,
                        action.gate.phrase(),
                        write.op.verb()
                    ));
                }
            }
            if !action.footprint.is_complete() {
                let mut gaps: Vec<String> = action
                    .footprint
                    .through
                    .iter()
                    .map(Unfollowed::phrase)
                    .collect();
                gaps.extend(
                    action
                        .footprint
                        .opaque
                        .iter()
                        .map(|why| why.replace("unknown: ", "")),
                );
                unproven.push(format!(
                    "`{}`, which {} can run, may write it through {}",
                    action.name,
                    action.gate.phrase(),
                    gaps.join(", ")
                ));
            }
        }
        verdict(broken, unproven)
    }

    /// The document, as `EXPOSURE.md` holds it. Byte-stable for a given build:
    /// no timestamp, no version, every list sorted — a file that changes when
    /// the app has not cannot be diffed, and one nobody can diff is not a review.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Exposure\n\n");
        out.push_str(
            "What this app exposes, and to whom. Derived by `albedo exposure` from the source — \
             nobody wrote it, so regenerate it (`albedo exposure --write`) rather than edit it. \
             `albedo exposure --check` fails when the source no longer derives this file, so a \
             change that alters what the app exposes arrives with a diff of this page.\n",
        );

        self.render_promises(&mut out);
        self.render_pages(&mut out);
        self.render_actions(&mut out);
        self.render_jobs(&mut out);
        self.render_collections(&mut out);
        self.render_outward(&mut out);
        self.render_notices(&mut out);
        render_not_derived(&mut out);
        out
    }

    fn render_promises(&self, out: &mut String) {
        if self.promises.is_empty() {
            return;
        }
        out.push_str("\n## Promises\n\n");
        out.push_str(
            "Written by the app's owner under `exposure.never` in `albedo.config.ts`. The build \
             fails when the derivation breaks one or cannot prove it.\n\n",
        );
        for result in &self.promises {
            let text = &result.promise.text;
            match &result.verdict {
                Verdict::Holds => {
                    let _ = writeln!(out, "- **kept** · never: {text}");
                }
                Verdict::Broken(why) => {
                    let _ = writeln!(out, "- **BROKEN** · never: {text} — {}", why.join("; "));
                }
                Verdict::Unproven(why) => {
                    let _ = writeln!(out, "- **NOT PROVEN** · never: {text} — {}", why.join("; "));
                }
            }
        }
    }

    fn render_pages(&self, out: &mut String) {
        out.push_str("\n## Pages\n\n");
        if self.pages.is_empty() {
            out.push_str("No pages.\n");
            return;
        }
        out.push_str("| Page | Who can open it | What it reads | JavaScript it loads |\n");
        out.push_str("|---|---|---|---|\n");
        for page in &self.pages {
            let reads = if page.reads.is_empty() {
                "nothing".to_string()
            } else {
                page.reads
                    .iter()
                    .map(read_phrase)
                    .collect::<Vec<_>>()
                    .join("<br>")
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                page.route,
                page.audience.phrase(),
                reads,
                javascript_phrase(page)
            );
        }
    }

    fn render_actions(&self, out: &mut String) {
        out.push_str("\n## Actions\n\n");
        if self.actions.is_empty() {
            out.push_str("No actions.\n");
            return;
        }
        out.push_str("| Action | Who can run it | What it writes | Also |\n");
        out.push_str("|---|---|---|---|\n");
        for action in &self.actions {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                action.name,
                action.gate.phrase(),
                self.writes_phrase(&action.footprint, Writer::Action),
                effects_phrase(&action.footprint)
            );
        }
    }

    fn render_jobs(&self, out: &mut String) {
        if self.jobs.is_empty() && self.webhooks.is_empty() {
            return;
        }
        out.push_str("\n## Background\n\n");
        if !self.webhooks.is_empty() {
            for hook in &self.webhooks {
                let principal = hook.principal.as_ref().map_or_else(
                    || "runs it for nobody".to_string(),
                    |path| format!("runs it for the user named at `{path}` in the payload"),
                );
                let _ = writeln!(
                    out,
                    "- **Webhook `{}`:** anyone may POST to `{}`; a delivery is accepted only \
                     with a valid `{}` signature, queues job `{}`, and {principal}.",
                    hook.name, hook.path, hook.signature, hook.job
                );
            }
            out.push('\n');
        }
        if self.jobs.is_empty() {
            return;
        }
        out.push_str("| Job | Started by | Runs for | What it writes | Also |\n");
        out.push_str("|---|---|---|---|---|\n");
        for job in &self.jobs {
            let started: Vec<String> = job.triggers.iter().map(trigger_phrase).collect();
            let started = if started.is_empty() {
                "nothing in this app".to_string()
            } else {
                started.join("<br>")
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} |",
                job.name,
                started,
                runs_for_phrase(job),
                self.writes_phrase(&job.footprint, Writer::Job),
                effects_phrase(&job.footprint)
            );
        }
    }

    fn render_collections(&self, out: &mut String) {
        out.push_str("\n## Data\n\n");
        if self.collections.is_empty() {
            out.push_str("No collections are declared.\n");
            return;
        }
        out.push_str(
            "| Collection | Who can read its rows | Who can add a row | Who can change a row |\n",
        );
        out.push_str("|---|---|---|---|\n");
        for collection in &self.collections {
            let readers = if collection.readers.is_empty() {
                "no page reads it".to_string()
            } else {
                readers_phrase(collection)
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                collection.name,
                readers,
                self.adders_phrase(collection),
                self.changers_phrase(collection)
            );
        }
    }

    fn render_outward(&self, out: &mut String) {
        let outward = &self.outward;
        out.push_str("\n## Beyond the pages\n\n");
        if outward.sign_in.is_empty() {
            out.push_str("- **Sign-in:** none — every request is anonymous.\n");
        } else {
            let _ = writeln!(out, "- **Sign-in:** {}.", ticked(&outward.sign_in));
        }
        if !outward.roles.is_empty() {
            let _ = writeln!(out, "- **Roles:** {}.", ticked(&outward.roles));
        }
        if outward.sources.is_empty() {
            out.push_str(
                "- **Declared outside services:** none. Private and loopback addresses are \
                 refused; undeclared public hosts are not.\n",
            );
        } else {
            let _ = writeln!(
                out,
                "- **Declared outside services:** {}. Private and loopback addresses are refused \
                 unless declared here; undeclared public hosts are not.",
                outward
                    .sources
                    .iter()
                    .map(|(name, host)| format!("`{name}` → {host}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        match &outward.email {
            Some(provider) => {
                let _ = writeln!(out, "- **Email:** sent through `{provider}`.");
            }
            None => out.push_str("- **Email:** none.\n"),
        }
        if outward.uploads.is_empty() {
            out.push_str("- **Uploads:** none accepted.\n");
        } else {
            let _ = writeln!(
                out,
                "- **Uploads:** {}.",
                outward
                    .uploads
                    .iter()
                    .map(|(name, rule)| format!("`{name}` ({rule})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if let Some(module) = &outward.middleware {
            let _ = writeln!(
                out,
                "- **Middleware:** `{module}` runs before every page it matches. It can refuse, \
                 redirect or rewrite a request; it cannot grant one."
            );
        }
    }

    fn render_notices(&self, out: &mut String) {
        out.push_str("\n## Worth a look\n\n");
        if self.notices.is_empty() {
            out.push_str("Nothing.\n");
            return;
        }
        for notice in &self.notices {
            let _ = writeln!(out, "- {}", notice.sentence());
        }
    }

    fn writes_phrase(&self, footprint: &WriteFootprint, writer: Writer) -> String {
        let mut lines: Vec<String> = footprint
            .writes
            .iter()
            .map(|write| {
                let mut line = format!("{} `{}`", write.op.verb(), write.collection);
                if let Some(collection) = self.collection(&write.collection) {
                    let qualifier = match (write.op, writer) {
                        (WriteOp::Append, Writer::Action) if collection.owned => {
                            Some("as the caller's own row; signed-in only")
                        }
                        (WriteOp::Append, Writer::Job) if collection.owned => {
                            Some("as the row of the user it runs for")
                        }
                        (op, _) if op.changes_rows() && collection.edit == EditRule::Anyone => {
                            Some("any row")
                        }
                        (op, Writer::Action) if op.changes_rows() => {
                            Some("only rows the caller added")
                        }
                        (op, Writer::Job) if op.changes_rows() => {
                            Some("only rows of the user it runs for")
                        }
                        _ => None,
                    };
                    if let Some(qualifier) = qualifier {
                        let _ = write!(line, " ({qualifier})");
                    }
                }
                if let Some(job) = &write.via_job {
                    let _ = write!(line, " through job `{job}`");
                }
                line
            })
            .collect();
        lines.extend(footprint.opaque.iter().cloned());
        if !footprint.through.is_empty() {
            let calls: Vec<String> = footprint.through.iter().map(Unfollowed::phrase).collect();
            lines.push(format!(
                "may write more through {} (not followed)",
                calls.join(", ")
            ));
        }
        if lines.is_empty() {
            "nothing".to_string()
        } else {
            lines.join("<br>")
        }
    }

    fn adders_phrase(&self, collection: &CollectionExposure) -> String {
        if collection.appended_by.is_empty() {
            return "no one: nothing in this app adds rows".to_string();
        }
        let writers = self.writers_phrase(&collection.appended_by);
        if collection.owned {
            format!("each signed-in user, as their own row, through {writers}")
        } else {
            writers
        }
    }

    fn changers_phrase(&self, collection: &CollectionExposure) -> String {
        if collection.changed_by.is_empty() {
            return "no one: nothing in this app updates or removes rows".to_string();
        }
        let rule = match collection.edit {
            EditRule::Author => "only the user who added the row",
            EditRule::Anyone => "**any caller, any row**",
        };
        format!(
            "{rule}, through {}",
            self.writers_phrase(&collection.changed_by)
        )
    }

    /// `` `save` (signed-in users), job `sync` (for each user) `` — each writer
    /// with who can make it write.
    fn writers_phrase(&self, writers: &[String]) -> String {
        writers
            .iter()
            .map(|writer| {
                let job = || {
                    self.jobs.iter().find(|j| &j.name == writer).map_or_else(
                        || format!("`{writer}`"),
                        |job| format!("job `{writer}` (for {})", runs_for_phrase(job)),
                    )
                };
                self.actions
                    .iter()
                    .find(|a| &a.name == writer)
                    .map_or_else(job, |action| {
                        format!("`{writer}` ({})", action.gate.phrase())
                    })
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Who a footprint belongs to, which decides how its writes are worded.
#[derive(Clone, Copy)]
enum Writer {
    Action,
    Job,
}

fn verdict(broken: Vec<String>, unproven: Vec<String>) -> Verdict {
    if !broken.is_empty() {
        Verdict::Broken(broken)
    } else if !unproven.is_empty() {
        Verdict::Unproven(unproven)
    } else {
        Verdict::Holds
    }
}

fn ticked(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_not_derived(out: &mut String) {
    out.push_str("\n## Not derived here\n\n");
    out.push_str(
        "- Code inside npm packages runs in the same engine as the app and is not read by this \
         derivation; a call into one is named where it occurs, and a write promise covering it \
         is not proven.\n\
         - Calls the derivation cannot follow are named where they occur, above.\n\
         - What middleware decides is not listed. It can refuse, redirect or rewrite a request; \
         it cannot grant one.\n\
         - Handlers registered in Rust on the server builder are outside it.\n",
    );
}

fn javascript_phrase(page: &PageExposure) -> String {
    let mut parts = Vec::new();
    if !page.islands.is_empty() {
        let word = if page.islands.len() == 1 {
            "island"
        } else {
            "islands"
        };
        parts.push(format!("{word} {}", ticked(&page.islands)));
    }
    if !page.runtime.is_empty() {
        parts.push(format!("runtime {}", ticked(&page.runtime)));
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join("<br>")
    }
}

fn effects_phrase(footprint: &WriteFootprint) -> String {
    if footprint.effects.is_empty() {
        "—".to_string()
    } else {
        footprint
            .effects
            .iter()
            .map(Effect::phrase)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn trigger_phrase(trigger: &Trigger) -> String {
    match trigger {
        Trigger::Schedule { schedule, .. } => format!("schedule `{schedule}`"),
        Trigger::Action { action } => format!("action `{action}`"),
        Trigger::Webhook { webhook } => format!("webhook `{webhook}`"),
        Trigger::Job { job } => format!("job `{job}`"),
    }
}

fn runs_for_phrase(job: &JobExposure) -> String {
    if job.runs_for.is_empty() {
        "whoever queues it".to_string()
    } else {
        job.runs_for
            .iter()
            .map(|whom| whom.phrase())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn read_phrase(read: &PageRead) -> String {
    let what = match &read.subject {
        ReadSubject::Topic { name } => format!("`{name}`: every row"),
        ReadSubject::Collection { collection, column } => match &read.key {
            ReachKey::Principal => {
                format!("`{collection}`: rows whose `{column}` is the signed-in user")
            }
            ReachKey::Param { param } => {
                format!("`{collection}`: rows whose `{column}` is the URL's `{param}`")
            }
            ReachKey::Everyone => format!("`{collection}`: every row"),
        },
        ReadSubject::Source { source, route } => match &read.key {
            ReachKey::Param { param } => {
                format!("`{source}.{route}` (outside service), chosen by the URL's `{param}`")
            }
            _ => format!("`{source}.{route}` (outside service)"),
        },
    };
    match &read.columns {
        Some(columns) if !columns.is_empty() => format!("{what} — sends {}", ticked(columns)),
        _ => format!("{what} — sends every field"),
    }
}

/// Who reads a collection's rows, one line per (audience, key), naming every
/// page that reads it that way.
fn readers_phrase(collection: &CollectionExposure) -> String {
    let column = collection.partition_by.as_deref().unwrap_or("the key");
    let mut grouped: BTreeMap<(&Audience, &ReachKey), Vec<&str>> = BTreeMap::new();
    for reader in &collection.readers {
        grouped
            .entry((&reader.audience, &reader.key))
            .or_default()
            .push(reader.route.as_str());
    }
    grouped
        .into_iter()
        .map(|((audience, key), routes)| {
            let what = match key {
                ReachKey::Everyone => "every row".to_string(),
                ReachKey::Principal => format!("only rows whose `{column}` is themselves"),
                ReachKey::Param { param } => {
                    format!("the rows of any `{column}` they can name (`{param}`)")
                }
            };
            let routes: Vec<String> = routes.iter().map(|route| format!("`{route}`")).collect();
            format!("{}: {what}, on {}", audience.phrase(), routes.join(", "))
        })
        .collect::<Vec<_>>()
        .join("<br>")
}

/// The `/_albedo/…` scripts a page's HTML loads, by file name.
fn shell_scripts(shell: &HtmlShell) -> Vec<String> {
    let mut found = BTreeSet::new();
    for html in [
        &shell.doctype_and_head,
        &shell.body_open,
        &shell.body_close,
        &shell.shim_script,
    ] {
        for after_open in html.split("<script").skip(1) {
            let tag = after_open.split('>').next().unwrap_or_default();
            let src = tag
                .split_once("src=\"")
                .and_then(|(_, rest)| rest.split('"').next());
            if let Some(name) = src.and_then(|src| src.strip_prefix("/_albedo/")) {
                found.insert(name.to_string());
            }
        }
    }
    found.into_iter().collect()
}

fn derive_page(pattern: &str, route: &RouteManifest) -> PageExposure {
    let columns_for = |key: &str| route.shared_slot_columns.get(key).cloned();
    let mut reads = Vec::new();

    for topic in &route.shared_slot_topics {
        reads.push(PageRead {
            binding: topic.clone(),
            subject: ReadSubject::Topic {
                name: topic.clone(),
            },
            key: ReachKey::Everyone,
            columns: columns_for(topic),
        });
    }
    for partition in &route.shared_slot_partitions {
        reads.push(PageRead {
            binding: partition.binding.clone(),
            subject: ReadSubject::Collection {
                collection: partition.collection.clone(),
                column: partition.column.clone(),
            },
            key: match &partition.key {
                PartitionKeySource::RouteParam(param) => ReachKey::Param {
                    param: param.clone(),
                },
                PartitionKeySource::Identity => ReachKey::Principal,
            },
            columns: columns_for(&partition.collection),
        });
    }
    for source in &route.shared_slot_sources {
        let param = source.args.iter().find_map(|arg| match arg {
            SourceArgSpec::Param { param, .. } => Some(param.clone()),
            SourceArgSpec::Literal { .. } => None,
        });
        reads.push(PageRead {
            binding: source.binding.clone(),
            subject: ReadSubject::Source {
                source: source.source.clone(),
                route: source.route.clone(),
            },
            key: param.map_or(ReachKey::Everyone, |param| ReachKey::Param { param }),
            columns: columns_for(&format!("aperture:{}.{}", source.source, source.route)),
        });
    }
    reads.sort();
    reads.dedup();

    let mut islands: Vec<String> = route
        .tier_c
        .iter()
        .map(|node| node.component_id.clone())
        .collect();
    islands.sort();
    islands.dedup();

    let mut actions: Vec<String> = route.action_ids.iter().map(|a| a.name.clone()).collect();
    actions.sort();
    actions.dedup();

    PageExposure {
        route: pattern.to_string(),
        audience: Audience::from_route(&route.auth),
        reads,
        islands,
        runtime: page_scripts(route),
        actions,
    }
}

/// The `/_albedo/…` scripts a page loads: its shell's, plus (T-0147) the
/// route-entry owner every page with an island loads — hydrated or serve-wired
/// alike. The rest of the closing block (`client.js`, island code, the binding
/// driver, package chunks) is not listed yet: deriving the list from rendered
/// pages is T-0101.
fn page_scripts(route: &RouteManifest) -> Vec<String> {
    let mut scripts = shell_scripts(&route.shell);
    let hydrates = route
        .tier_c
        .iter()
        .any(|node| node.hydration_mode != crate::manifest::schema::HydrationMode::None);
    let owner = "island-roots.js".to_string();
    if hydrates && !scripts.contains(&owner) {
        scripts.push(owner);
        scripts.sort();
    }
    scripts
}

/// Every component with inline `on*` handlers that reach past the browser.
///
/// The server registers every handler with the action door under a proxy id
/// (`allocate_proxy_id`), and gates it with the loosest gate among the pages
/// whose manifest lists it (`RouteManifest::handler_ids`) — ungated when a
/// public page renders it, or when no page does. The footprint is the
/// component's whole body: a superset of anything any of its handlers can
/// reach, because a handler bound as `onClick={save}` runs a closure the body
/// declares. A component whose body touches nothing beyond its own state is a
/// browser-only island and is not listed.
fn derive_handler_components(
    routes: &[(&String, &RouteManifest)],
    project: &Project<'_>,
    reach: &BTreeMap<&str, BTreeSet<String>>,
    scanner: &Scanner<'_>,
    job_footprints: &BTreeMap<String, WriteFootprint>,
) -> Vec<ActionExposure> {
    let mut pages_by_handler: BTreeMap<u32, Vec<(&str, &RouteAuth)>> = BTreeMap::new();
    for (pattern, route) in routes {
        for entry in &route.handler_ids {
            pages_by_handler
                .entry(entry.action_id)
                .or_default()
                .push((pattern.as_str(), &route.auth));
        }
    }

    let mut out = Vec::new();
    for (module_spec, module) in &project.modules {
        let mut names: Vec<&String> = module.functions.keys().collect();
        names.sort();
        for function_name in names {
            let Some(function) = module.functions.get(function_name) else {
                continue;
            };
            let handlers =
                crate::transforms::events::extract_handlers_in_function(&function.body_stmts);
            if handlers.is_empty() {
                continue;
            }
            let mut declared_on: BTreeSet<String> = BTreeSet::new();
            let mut gates: Vec<&RouteAuth> = Vec::new();
            for handler in &handlers {
                let proxy_id = crate::runtime::allocate_proxy_id(
                    module_spec,
                    function_name,
                    &handler.event_name,
                    handler.handler_idx,
                );
                for (route, auth) in pages_by_handler.get(&proxy_id).into_iter().flatten() {
                    declared_on.insert((*route).to_string());
                    gates.push(auth);
                }
            }
            let mut footprint = scanner.scan_handler(
                module_spec,
                module,
                &function.params,
                Body::Stmts(&function.body_stmts),
            );
            footprint.absorb(scanner.initializer_footprint(
                module_spec,
                module,
                &declared_names(module),
            ));
            fold_enqueued_jobs(&mut footprint, job_footprints);
            footprint.normalize();
            if footprint.writes.is_empty()
                && footprint.effects.is_empty()
                && footprint.is_complete()
            {
                continue;
            }
            let loosest = RouteAuth::loosest(gates);
            let gate = if declared_on.is_empty() || loosest.allows_anonymous() {
                Gate::default()
            } else {
                Gate(vec![Audience::from_route(&loosest)])
            };
            let mut events: Vec<String> = handlers
                .iter()
                .map(|handler| {
                    let mut chars = handler.event_name.chars();
                    chars.next().map_or_else(String::new, |first| {
                        format!("on{}{}", first.to_ascii_uppercase(), chars.as_str())
                    })
                })
                .collect();
            events.sort();
            events.dedup();
            out.push(ActionExposure {
                name: format!("{function_name} ({})", events.join(", ")),
                module: (*module_spec).to_string(),
                declared_on: declared_on.into_iter().collect(),
                rendered_on: reach
                    .iter()
                    .filter(|(_, modules)| modules.contains(*module_spec))
                    .map(|(route, _)| (*route).to_string())
                    .collect(),
                gate,
                footprint,
                kind: ActionKind::Handlers,
            });
        }
    }
    out
}

/// Each declared job's footprint, by name, read from its handler in
/// `src/jobs.ts` — including what every job it enqueues writes, however deep
/// the chain, so an action that starts the first job carries the last one's
/// writes.
fn derive_job_footprints(
    scanner: &Scanner<'_>,
    jobs: Option<&crate::jobs::JobsDecl>,
) -> BTreeMap<String, WriteFootprint> {
    close_over_enqueues(&direct_job_footprints(scanner, jobs))
}

/// Fold into each job the writes and gaps of every job it reaches through
/// `enqueue`, marked with the job that makes them. Cycles terminate: a job is
/// visited once per closure.
fn close_over_enqueues(
    direct: &BTreeMap<String, WriteFootprint>,
) -> BTreeMap<String, WriteFootprint> {
    let queued = |footprint: &WriteFootprint| -> Vec<String> {
        footprint
            .effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::QueuesJob { job: Some(job) } => Some(job.clone()),
                _ => None,
            })
            .collect()
    };
    direct
        .iter()
        .map(|(name, own)| {
            let mut closed = own.clone();
            let mut seen: BTreeSet<&str> = BTreeSet::from([name.as_str()]);
            let mut stack = queued(own);
            while let Some(next) = stack.pop() {
                let Some((key, reached)) = direct.get_key_value(next.as_str()) else {
                    continue;
                };
                if !seen.insert(key.as_str()) {
                    continue;
                }
                closed
                    .writes
                    .extend(reached.writes.iter().map(|write| Write {
                        via_job: Some(write.via_job.clone().unwrap_or_else(|| key.clone())),
                        ..write.clone()
                    }));
                closed
                    .through
                    .extend(reached.through.iter().map(|call| Unfollowed {
                        package: call.package.clone(),
                        call: call.call.clone(),
                        in_job: Some(call.in_job.clone().unwrap_or_else(|| key.clone())),
                    }));
                closed.opaque.extend(
                    reached
                        .opaque
                        .iter()
                        .map(|why| format!("{why} (in job `{key}`)")),
                );
                stack.extend(queued(reached));
            }
            closed.normalize();
            (name.clone(), closed)
        })
        .collect()
}

fn direct_job_footprints(
    scanner: &Scanner<'_>,
    jobs: Option<&crate::jobs::JobsDecl>,
) -> BTreeMap<String, WriteFootprint> {
    let Some(jobs) = jobs else {
        return BTreeMap::new();
    };
    let Some(module) = scanner.project.modules.get(jobs.entry.as_str()) else {
        return BTreeMap::new();
    };
    jobs.jobs
        .iter()
        .map(|job| {
            let handler = module
                .module_constants
                .iter()
                .find(|(name, _)| *name == job.name)
                .and_then(|(_, init)| match init {
                    Expr::Call(call) => call.args.get(1).map(|arg| arg.expr.as_ref()),
                    _ => None,
                });
            let mut footprint = match handler {
                Some(Expr::Arrow(arrow)) => {
                    let params: Vec<ParamBinding> = arrow
                        .params
                        .iter()
                        .map(crate::runtime::eval::expr::param_from_pat)
                        .collect();
                    let body = match &*arrow.body {
                        swc_ecma_ast::BlockStmtOrExpr::BlockStmt(block) => {
                            Body::Stmts(&block.stmts)
                        }
                        swc_ecma_ast::BlockStmtOrExpr::Expr(expr) => Body::Expr(expr),
                    };
                    scanner.scan_handler(&jobs.entry, module, &params, body)
                }
                Some(Expr::Fn(function)) => {
                    let params: Vec<ParamBinding> = function
                        .function
                        .params
                        .iter()
                        .map(|param| crate::runtime::eval::expr::param_from_pat(&param.pat))
                        .collect();
                    function
                        .function
                        .body
                        .as_ref()
                        .map_or_else(WriteFootprint::default, |block| {
                            scanner.scan_handler(
                                &jobs.entry,
                                module,
                                &params,
                                Body::Stmts(&block.stmts),
                            )
                        })
                }
                _ => WriteFootprint {
                    opaque: vec![format!(
                        "unknown: the handler of `{}` is not a function literal",
                        job.name
                    )],
                    ..WriteFootprint::default()
                },
            };
            let mut declared = declared_names(module);
            declared.extend(
                jobs.jobs
                    .iter()
                    .map(|declared_job| declared_job.name.as_str()),
            );
            footprint.absorb(scanner.initializer_footprint(&jobs.entry, module, &declared));
            footprint.normalize();
            (job.name.clone(), footprint)
        })
        .collect()
}

/// An action that enqueues a job by name makes that job's writes, for the
/// same caller — so they belong in the action's footprint, marked.
fn fold_enqueued_jobs(footprint: &mut WriteFootprint, jobs: &BTreeMap<String, WriteFootprint>) {
    let queued: Vec<String> = footprint
        .effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::QueuesJob { job: Some(job) } => Some(job.clone()),
            _ => None,
        })
        .collect();
    for name in queued {
        let Some(job) = jobs.get(&name) else { continue };
        for write in &job.writes {
            footprint.writes.push(Write {
                via_job: Some(write.via_job.clone().unwrap_or_else(|| name.clone())),
                ..write.clone()
            });
        }
        footprint
            .through
            .extend(job.through.iter().map(|call| Unfollowed {
                package: call.package.clone(),
                call: call.call.clone(),
                in_job: Some(call.in_job.clone().unwrap_or_else(|| name.clone())),
            }));
        footprint.opaque.extend(
            job.opaque
                .iter()
                .map(|why| format!("{why} (in job `{name}`)")),
        );
    }
}

fn derive_webhooks(
    webhooks: &BTreeMap<String, crate::webhook::WebhookDecl>,
) -> Vec<WebhookExposure> {
    webhooks
        .iter()
        .map(|(name, decl)| WebhookExposure {
            name: name.clone(),
            path: decl.path.clone(),
            signature: serde_json::to_value(decl.signature)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_else(|| "signed".to_string()),
            job: decl.job.clone(),
            principal: decl.principal.clone(),
        })
        .collect()
}

fn derive_jobs(
    jobs: Option<&crate::jobs::JobsDecl>,
    footprints: &BTreeMap<String, WriteFootprint>,
    actions: &[ActionExposure],
    webhooks: &[WebhookExposure],
) -> Vec<JobExposure> {
    let Some(jobs) = jobs else {
        return Vec::new();
    };
    let mut out: Vec<JobExposure> = jobs
        .jobs
        .iter()
        .map(|job| {
            let mut triggers = Vec::new();
            if let Some(schedule) = &job.schedule_source {
                triggers.push(Trigger::Schedule {
                    schedule: schedule.clone(),
                    per_user: job.fan_out == Some(crate::jobs::FanOut::Users),
                });
            }
            for action in actions {
                let queues_it = action.footprint.effects.iter().any(|effect| {
                    matches!(effect, Effect::QueuesJob { job: Some(queued) } if *queued == job.name)
                });
                if queues_it {
                    triggers.push(Trigger::Action {
                        action: action.name.clone(),
                    });
                }
            }
            for hook in webhooks.iter().filter(|hook| hook.job == job.name) {
                triggers.push(Trigger::Webhook {
                    webhook: hook.name.clone(),
                });
            }
            for (parent, footprint) in footprints {
                let queues_it = footprint.effects.iter().any(|effect| {
                    matches!(effect, Effect::QueuesJob { job: Some(queued) } if *queued == job.name)
                });
                if queues_it && *parent != job.name {
                    triggers.push(Trigger::Job {
                        job: parent.clone(),
                    });
                }
            }
            triggers.sort();
            triggers.dedup();
            JobExposure {
                name: job.name.clone(),
                triggers,
                runs_for: Vec::new(),
                footprint: footprints.get(&job.name).cloned().unwrap_or_default(),
            }
        })
        .collect();
    close_runs_for(&mut out, webhooks);
    out.sort_by(|left, right| left.name.cmp(&right.name));
    out
}

/// Each job runs for whoever its direct triggers run it for, plus everyone the
/// jobs that enqueue it run for — to a fixpoint, so a chain of any length
/// carries the first job's authority to the last, and a cycle terminates.
fn close_runs_for(jobs: &mut [JobExposure], webhooks: &[WebhookExposure]) {
    let direct = |trigger: &Trigger| match trigger {
        Trigger::Schedule { per_user: true, .. } => Some(RunsFor::EachUser),
        Trigger::Schedule {
            per_user: false, ..
        } => Some(RunsFor::Nobody),
        Trigger::Action { .. } => Some(RunsFor::Caller),
        Trigger::Webhook { webhook } => Some(
            if webhooks
                .iter()
                .any(|hook| hook.name == *webhook && hook.principal.is_some())
            {
                RunsFor::PayloadUser
            } else {
                RunsFor::Nobody
            },
        ),
        Trigger::Job { .. } => None,
    };
    let mut whom: BTreeMap<String, BTreeSet<RunsFor>> = jobs
        .iter()
        .map(|job| {
            (
                job.name.clone(),
                job.triggers.iter().filter_map(direct).collect(),
            )
        })
        .collect();
    loop {
        let mut changed = false;
        for job in jobs.iter() {
            for trigger in &job.triggers {
                let Trigger::Job { job: parent } = trigger else {
                    continue;
                };
                let inherited: Vec<RunsFor> = whom
                    .get(parent)
                    .map(|set| set.iter().copied().collect())
                    .unwrap_or_default();
                if let Some(own) = whom.get_mut(&job.name) {
                    for runs_for in inherited {
                        changed |= own.insert(runs_for);
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    for job in jobs.iter_mut() {
        job.runs_for = whom
            .remove(&job.name)
            .map(|set| set.into_iter().collect())
            .unwrap_or_default();
    }
}

fn derive_collections(
    pages: &[PageExposure],
    actions: &[ActionExposure],
    jobs: &[JobExposure],
    forge: &BTreeMap<String, crate::forge::CollectionDecl>,
) -> Vec<CollectionExposure> {
    let writers: Vec<(&str, &WriteFootprint)> = actions
        .iter()
        .map(|action| (action.name.as_str(), &action.footprint))
        .chain(jobs.iter().map(|job| (job.name.as_str(), &job.footprint)))
        .collect();

    forge
        .iter()
        .map(|(name, decl)| {
            let mut readers: Vec<CollectionReader> = pages
                .iter()
                .flat_map(|page| {
                    page.reads.iter().filter_map(move |read| {
                        let reads_it = match &read.subject {
                            ReadSubject::Topic { name: topic } => topic == name,
                            ReadSubject::Collection { collection, .. } => collection == name,
                            ReadSubject::Source { .. } => false,
                        };
                        reads_it.then(|| CollectionReader {
                            route: page.route.clone(),
                            audience: page.audience.clone(),
                            key: read.key.clone(),
                        })
                    })
                })
                .collect();
            readers.sort();
            readers.dedup();
            let owned = readers
                .iter()
                .any(|reader| reader.key == ReachKey::Principal);

            // A write that reaches this collection only through a job is the
            // job's own, and is listed once under the job's name.
            let writes_with = |pick: fn(WriteOp) -> bool| -> Vec<String> {
                let mut names: Vec<String> = writers
                    .iter()
                    .filter(|(_, footprint)| {
                        footprint.writes.iter().any(|write| {
                            &write.collection == name && pick(write.op) && write.via_job.is_none()
                        })
                    })
                    .map(|(writer, _)| (*writer).to_string())
                    .collect();
                names.sort();
                names.dedup();
                names
            };

            CollectionExposure {
                name: name.clone(),
                partition_by: decl.partition_by.clone(),
                owned,
                edit: decl.edit,
                readers,
                appended_by: writes_with(|op| op == WriteOp::Append),
                changed_by: writes_with(WriteOp::changes_rows),
            }
        })
        .collect()
}

fn derive_outward(decls: &Declarations<'_>, project: &Project<'_>) -> Outward {
    let sources = decls
        .sources
        .iter()
        .map(|(name, decl)| (name.clone(), host_of(&decl.base)))
        .collect();
    let mut roles = decls.auth.roles.clone();
    roles.sort();
    roles.dedup();
    let uploads = decls
        .uploads
        .iter()
        .map(|(name, decl)| {
            // The upload door refuses an anonymous file only for an owner-only
            // bucket (`uploads.rs`): a file nobody owns could never be read back.
            // Every other bucket takes files from anyone, and that is the line
            // a reviewer most needs.
            let (from, read) = match decl.read {
                crate::upload::ReadRule::Owner => ("signed-in users", "the user who uploaded it"),
                crate::upload::ReadRule::SignedIn => {
                    ("**anyone, signed in or not**", "any signed-in user")
                }
                crate::upload::ReadRule::Public => {
                    ("**anyone, signed in or not**", "anyone with the link")
                }
            };
            let types = decl
                .accept
                .as_ref()
                .filter(|accept| !accept.is_empty())
                .map_or_else(|| "any type".to_string(), |accept| accept.join(", "));
            let size = decl
                .max_bytes
                .clone()
                .unwrap_or_else(|| "the default size limit".to_string());
            (
                name.clone(),
                format!("uploaded by {from}, read back by {read}; {types}, up to {size}"),
            )
        })
        .collect();
    let middleware = crate::middleware::declare::ENTRY_NAMES
        .iter()
        .find(|name| project.modules.contains_key(**name))
        .map(|name| format!("src/{name}"));
    Outward {
        sources,
        sign_in: decls.auth.providers.keys().cloned().collect(),
        roles,
        email: decls.email.map(|email| email.provider.as_str().to_string()),
        uploads,
        middleware,
    }
}

/// `https://api.github.com/v3` → `api.github.com`. A base that does not parse
/// is shown as written: the document must not invent a host.
fn host_of(base: &str) -> String {
    url::Url::parse(base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| base.to_string())
}

fn derive_notices(
    pages: &[PageExposure],
    actions: &[ActionExposure],
    jobs: &[JobExposure],
    collections: &[CollectionExposure],
    decls: &Declarations<'_>,
) -> Vec<Notice> {
    let forge = decls.forge;
    let mut notices = BTreeSet::new();
    let page_audience: BTreeMap<&str, &Audience> = pages
        .iter()
        .map(|page| (page.route.as_str(), &page.audience))
        .collect();

    for action in actions {
        if action.declared_on.is_empty() {
            let gated_renderers: Vec<(String, Audience)> = action
                .rendered_on
                .iter()
                .filter_map(|route| {
                    page_audience
                        .get(route.as_str())
                        .filter(|audience| ***audience != Audience::Anyone)
                        .map(|audience| (route.clone(), (*audience).clone()))
                })
                .collect();
            notices.insert(Notice::UngatedAction {
                action: action.name.clone(),
                module: action.module.clone(),
                gated_renderers,
            });
        }
        for effect in &action.footprint.effects {
            if let Effect::QueuesJob { job: Some(job) } = effect {
                let declared = decls
                    .jobs
                    .is_some_and(|declared_jobs| declared_jobs.get(job).is_some());
                if !declared && !job.starts_with(crate::jobs::BUILTIN_PREFIX) {
                    notices.insert(Notice::UndeclaredJob {
                        action: action.name.clone(),
                        job: job.clone(),
                    });
                }
            }
        }
    }

    let writers = actions
        .iter()
        .map(|action| (action.name.as_str(), &action.footprint))
        .chain(jobs.iter().map(|job| (job.name.as_str(), &job.footprint)));
    for (writer, footprint) in writers {
        for write in &footprint.writes {
            if write.via_job.is_none() && !forge.contains_key(&write.collection) {
                notices.insert(Notice::UndeclaredCollection {
                    writer: writer.to_string(),
                    collection: write.collection.clone(),
                });
            }
        }
    }

    for page in pages {
        for read in &page.reads {
            match (&read.subject, &read.key) {
                (ReadSubject::Topic { name }, ReachKey::Everyone)
                    if page.audience != Audience::Anyone && forge.contains_key(name) =>
                {
                    notices.insert(Notice::WholeCollectionBehindGate {
                        route: page.route.clone(),
                        collection: name.clone(),
                        audience: page.audience.clone(),
                    });
                }
                (subject @ ReadSubject::Collection { .. }, ReachKey::Param { param }) => {
                    notices.insert(Notice::SelectedByParameter {
                        route: page.route.clone(),
                        subject: subject.to_string(),
                        param: param.clone(),
                    });
                }
                _ => {}
            }
        }
    }

    for collection in collections {
        if collection.edit == EditRule::Anyone {
            notices.insert(Notice::AnyoneEdits {
                collection: collection.name.clone(),
            });
        }
    }

    notices.into_iter().collect()
}

// ── Reading bodies ───────────────────────────────────────────────────────────

/// JavaScript and Web globals a body may call that cannot reach FORGE. A call
/// rooted at any other name the derivation cannot resolve is named instead —
/// deliberately not `globalThis`, `window` or `self`, through which an ambient
/// write could be reached by property.
///
/// `document` is here because the server engine defines none and the browser's
/// carries no ambient write: an effect that sets `document.title` writes no
/// collection. A module's own `document` is still followed.
const JS_GLOBALS: &[&str] = &[
    "AbortController",
    "Infinity",
    "NaN",
    "Array",
    "ArrayBuffer",
    "BigInt",
    "Boolean",
    "DataView",
    "Date",
    "Error",
    "Headers",
    "Intl",
    "JSON",
    "Map",
    "Math",
    "Number",
    "Object",
    "Promise",
    "RangeError",
    "Reflect",
    "RegExp",
    "Request",
    "Response",
    "Set",
    "String",
    "Symbol",
    "TextDecoder",
    "TextEncoder",
    "TypeError",
    "URL",
    "URLSearchParams",
    "Uint8Array",
    "WeakMap",
    "WeakSet",
    "atob",
    "btoa",
    "clearTimeout",
    "console",
    "crypto",
    "decodeURI",
    "decodeURIComponent",
    "document",
    "encodeURI",
    "encodeURIComponent",
    "isFinite",
    "isNaN",
    "parseFloat",
    "parseInt",
    "queueMicrotask",
    "setTimeout",
    "structuredClone",
    "undefined",
];

/// A function body, in either of the two shapes an arrow can have.
#[derive(Clone, Copy)]
enum Body<'a> {
    Expr(&'a Expr),
    Stmts(&'a [Stmt]),
}

impl<'a> Body<'a> {
    fn from_handler(body: &'a crate::transforms::events::HandlerBody) -> Self {
        match body {
            crate::transforms::events::HandlerBody::Expr(expr) => Self::Expr(expr),
            crate::transforms::events::HandlerBody::Block(stmts) => Self::Stmts(stmts),
        }
    }

    fn visit<V: Visit>(self, visitor: &mut V) {
        match self {
            Self::Expr(expr) => expr.visit_with(visitor),
            Self::Stmts(stmts) => stmts.iter().for_each(|stmt| stmt.visit_with(visitor)),
        }
    }
}

struct Scanner<'a> {
    project: &'a Project<'a>,
}

impl Scanner<'_> {
    /// Read a handler and every project function it calls.
    fn scan_handler(
        &self,
        module_spec: &str,
        module: &ParsedModule,
        params: &[ParamBinding],
        body: Body<'_>,
    ) -> WriteFootprint {
        let mut visited = BTreeSet::new();
        let at = Frame {
            module_spec,
            module,
        };
        let mut footprint = self.scan_fn(at, params, body, 0, &mut visited);
        footprint.normalize();
        footprint
    }

    /// What a module's constant initializers do. The action path seeds every
    /// constant of the dispatched module inside the action's own scope
    /// (`CompiledProject::invoke_action_quickjs`), where the ambient writes
    /// exist — so `const boot = remove("x", 1)` runs on every dispatch and
    /// belongs to every action, handler and job dispatched from that module.
    /// The declarations themselves (`action(…)`, `job(…)`) are excluded: they
    /// are the bodies, read on their own.
    fn initializer_footprint(
        &self,
        module_spec: &str,
        module: &ParsedModule,
        declarations: &BTreeSet<&str>,
    ) -> WriteFootprint {
        let mut visited = BTreeSet::new();
        let at = Frame {
            module_spec,
            module,
        };
        let mut footprint = WriteFootprint::default();
        for (name, init) in &module.module_constants {
            if declarations.contains(name.as_str()) {
                continue;
            }
            footprint.absorb(self.scan_fn(at, &[], Body::Expr(init), 0, &mut visited));
        }
        footprint.normalize();
        footprint
    }

    /// Read one function body, or one module constant's initializer.
    fn scan_fn(
        &self,
        at: Frame<'_>,
        params: &[ParamBinding],
        body: Body<'_>,
        depth: usize,
        visited: &mut BTreeSet<(String, String)>,
    ) -> WriteFootprint {
        let ambient = ambient_names(at.module);
        let locals = locals_of(params, body);
        let mut scan = BodyScan {
            ambient: &ambient,
            locals: &locals,
            writes: BTreeSet::new(),
            write_mentions: 0,
            writes_accounted: 0,
            enqueue_mentions: 0,
            enqueues_accounted: 0,
            call_roots: BTreeSet::new(),
            effects: BTreeSet::new(),
        };
        body.visit(&mut scan);
        let roots = std::mem::take(&mut scan.call_roots);
        let mut footprint = scan.into_footprint();

        for root in &roots {
            // LocalScan includes nested scopes. A nested parameter must not
            // hide a module helper used outside that scope; over-following a
            // shadowed helper is conservative. Module declarations also shadow
            // JavaScript globals such as JSON.
            let declared = at.module.functions.contains_key(root)
                || module_constant(at.module, root).is_some()
                || at.module.imports.contains_key(root)
                || at.module.module_bindings.contains(root);
            if ambient.contains_key(root)
                || (!declared && (locals.contains(root) || JS_GLOBALS.contains(&root.as_str())))
            {
                continue;
            }
            match self.follow(at, root, depth, visited) {
                Followed::Footprint(inner) => footprint.absorb(inner),
                Followed::Gap(package) => footprint
                    .through
                    .push(Unfollowed::named(root, package.as_deref())),
                Followed::Nothing => {}
            }
        }
        footprint
    }

    /// Follow one call out of a body into the function or value it names.
    fn follow(
        &self,
        at: Frame<'_>,
        root: &str,
        depth: usize,
        visited: &mut BTreeSet<(String, String)>,
    ) -> Followed {
        let (target, name, is_value) = match self.resolve_helper(at.module_spec, at.module, root) {
            Helper::Function {
                module_spec,
                module,
                name,
            } => (
                Frame {
                    module_spec,
                    module,
                },
                name,
                false,
            ),
            Helper::Constant {
                module_spec,
                module,
                name,
            } => (
                Frame {
                    module_spec,
                    module,
                },
                name,
                true,
            ),
            Helper::Data => return Followed::Nothing,
            Helper::Package { source } => return Followed::Gap(Some(source.to_string())),
            Helper::Unfollowable => return Followed::Gap(None),
        };
        if depth >= MAX_HELPER_DEPTH {
            return Followed::Gap(None);
        }
        if !visited.insert((target.module_spec.to_string(), name.to_string())) {
            // Already read on another path; its writes are in the footprint.
            return Followed::Nothing;
        }
        let next = depth.saturating_add(1);
        let inner = if is_value {
            module_constant(target.module, name)
                .map(|init| self.scan_fn(target, &[], Body::Expr(init), next, visited))
        } else {
            target.module.functions.get(name).map(|function| {
                self.scan_fn(
                    target,
                    &function.params,
                    Body::Stmts(&function.body_stmts),
                    next,
                    visited,
                )
            })
        };
        inner.map_or(Followed::Gap(None), Followed::Footprint)
    }

    /// Where a call rooted at `name` in `module` leads.
    fn resolve_helper<'p>(
        &'p self,
        module_spec: &'p str,
        module: &'p ParsedModule,
        name: &'p str,
    ) -> Helper<'p> {
        let is_action = module
            .action_declarations
            .iter()
            .any(|declaration| declaration.name == name);
        if module.functions.contains_key(name) && !is_action {
            return Helper::Function {
                module_spec,
                module,
                name,
            };
        }
        if !is_action {
            if let Some(init) = module_constant(module, name) {
                return constant_helper(module_spec, module, name, init);
            }
        }
        if let Some(import) = module.imports.get(name) {
            if !import.source.starts_with('.') {
                // ALBEDO's own modules and its React are implemented by ALBEDO,
                // so their effects are the ambient ones already counted. Any
                // other package is code this derivation does not read, and a
                // promise kept only by proof cannot treat it as harmless.
                return if is_framework_module(&import.source) {
                    Helper::Data
                } else {
                    Helper::Package {
                        source: import.source.as_str(),
                    }
                };
            }
            let Some(target_spec) = self
                .project
                .imports
                .get(module_spec)
                .and_then(|sources| sources.get(&import.source))
            else {
                return Helper::Unfollowable;
            };
            let Some((&target_spec, &target)) =
                self.project.modules.get_key_value(target_spec.as_str())
            else {
                return Helper::Unfollowable;
            };
            let export = if import.export_name == "default" {
                target.default_export.as_deref().unwrap_or("default")
            } else {
                import.export_name.as_str()
            };
            if target.functions.contains_key(export) {
                return Helper::Function {
                    module_spec: target_spec,
                    module: target,
                    name: export,
                };
            }
            if let Some(init) = module_constant(target, export) {
                return constant_helper(target_spec, target, export, init);
            }
            return Helper::Unfollowable;
        }
        Helper::Unfollowable
    }
}

/// Where a body is: its module, so calls in it resolve against that module's
/// imports and declarations.
#[derive(Clone, Copy)]
struct Frame<'f> {
    module_spec: &'f str,
    module: &'f ParsedModule,
}

/// What following one call produced.
enum Followed {
    /// The callee was read; this is what it does.
    Footprint(WriteFootprint),
    /// The callee could not be read: name it, with the package it belongs to
    /// when that is the reason.
    Gap(Option<String>),
    /// Nothing to add — plain data, a package, or a callee already read.
    Nothing,
}

/// Every name a body binds for itself, parameters included.
fn locals_of(params: &[ParamBinding], body: Body<'_>) -> BTreeSet<String> {
    let mut locals = LocalScan::default();
    for param in params {
        match param {
            ParamBinding::Ident(name) => {
                locals.names.insert(name.clone());
            }
            ParamBinding::Object(fields) => {
                for (_, local) in fields {
                    locals.names.insert(local.clone());
                }
            }
            ParamBinding::Ignore => {}
        }
    }
    // The whole body, so a closure declared after the line that calls it still
    // reads as local.
    body.visit(&mut locals);
    locals.names
}

enum Helper<'p> {
    /// A function declared in a project module.
    Function {
        module_spec: &'p str,
        module: &'p ParsedModule,
        name: &'p str,
    },
    /// A module constant whose value may hold functions: its initializer is
    /// read as a value.
    Constant {
        module_spec: &'p str,
        module: &'p ParsedModule,
        name: &'p str,
    },
    /// A module constant that is plain data — literals, arrays and objects of
    /// them. `plans.find(…)` on one calls a built-in, never the app.
    Data,
    /// An npm package: code this derivation does not read.
    Package { source: &'p str },
    /// Nothing the derivation can read.
    Unfollowable,
}

/// The constants of a module that are action declarations — read as bodies of
/// their own, never as initializers of each other.
fn declared_names(module: &ParsedModule) -> BTreeSet<&str> {
    module
        .action_declarations
        .iter()
        .map(|declaration| declaration.name.as_str())
        .collect()
}

/// ALBEDO's own modules and the React it implements. Their effects are the
/// ambient ones the scan already counts, so a call into one is not a gap.
fn is_framework_module(source: &str) -> bool {
    ["albedo", "react", "react-dom"].iter().any(|framework| {
        source == *framework
            || source
                .strip_prefix(framework)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn module_constant<'m>(module: &'m ParsedModule, name: &str) -> Option<&'m Expr> {
    module
        .module_constants
        .iter()
        .find(|(constant, _)| constant == name)
        .map(|(_, init)| init)
}

fn constant_helper<'p>(
    module_spec: &'p str,
    module: &'p ParsedModule,
    name: &'p str,
    init: &Expr,
) -> Helper<'p> {
    if is_inert(init) {
        Helper::Data
    } else {
        Helper::Constant {
            module_spec,
            module,
            name,
        }
    }
}

/// Whether a value is plain data: no function, call, reference or spread
/// anywhere in it, so nothing reached through it can be app code.
fn is_inert(expr: &Expr) -> bool {
    use swc_ecma_ast::{ArrayLit, ObjectLit, Prop, PropOrSpread};
    match expr {
        Expr::Lit(_) => true,
        Expr::Tpl(tpl) => tpl.exprs.iter().all(|inner| is_inert(inner)),
        Expr::Paren(paren) => is_inert(&paren.expr),
        Expr::Unary(unary) => is_inert(&unary.arg),
        Expr::Bin(bin) => is_inert(&bin.left) && is_inert(&bin.right),
        Expr::TsAs(cast) => is_inert(&cast.expr),
        Expr::TsConstAssertion(cast) => is_inert(&cast.expr),
        Expr::TsSatisfies(cast) => is_inert(&cast.expr),
        Expr::Array(ArrayLit { elems, .. }) => elems.iter().all(|elem| {
            elem.as_ref()
                .is_none_or(|elem| elem.spread.is_none() && is_inert(&elem.expr))
        }),
        Expr::Object(ObjectLit { props, .. }) => props.iter().all(|prop| match prop {
            PropOrSpread::Prop(prop) => match prop.as_ref() {
                Prop::KeyValue(kv) => {
                    !matches!(kv.key, PropName::Computed(_)) && is_inert(&kv.value)
                }
                _ => false,
            },
            PropOrSpread::Spread(_) => false,
        }),
        _ => false,
    }
}

/// The names that mean an ambient effect in this module: the globals, unless a
/// module-level declaration or a non-ALBEDO import shadows them, plus any alias
/// imported from an `albedo` module (`import { append as add } from "albedo/jobs"`).
fn ambient_names(module: &ParsedModule) -> HashMap<String, Ambient> {
    let mut names: HashMap<String, Ambient> = HashMap::new();
    for global in [
        "append",
        "update",
        "remove",
        "sendEmail",
        "enqueue",
        "fetch",
        "broadcast",
    ] {
        let shadowed = module.functions.contains_key(global)
            || module
                .module_constants
                .iter()
                .any(|(name, _)| name == global)
            || module.imports.contains_key(global);
        if !shadowed {
            if let Some(ambient) = Ambient::from_export(global) {
                names.insert(global.to_string(), ambient);
            }
        }
    }
    for (local, import) in &module.imports {
        if import.source == "albedo" || import.source.starts_with("albedo/") {
            if let Some(ambient) = Ambient::from_export(&import.export_name) {
                names.insert(local.clone(), ambient);
            }
        }
    }
    names
}

struct BodyScan<'a> {
    ambient: &'a HashMap<String, Ambient>,
    locals: &'a BTreeSet<String>,
    writes: BTreeSet<Write>,
    write_mentions: usize,
    writes_accounted: usize,
    enqueue_mentions: usize,
    enqueues_accounted: usize,
    call_roots: BTreeSet<String>,
    effects: BTreeSet<Effect>,
}

impl BodyScan<'_> {
    /// What the scan established, apart from the calls still to follow.
    fn into_footprint(self) -> WriteFootprint {
        let mut footprint = WriteFootprint::default();
        let rebound: Vec<&str> = self
            .ambient
            .iter()
            .filter(|(name, ambient)| {
                matches!(ambient, Ambient::Write(_)) && self.locals.contains(*name)
            })
            .map(|(name, _)| name.as_str())
            .collect();
        if rebound.is_empty() {
            footprint.writes = self.writes.into_iter().collect();
            if self.write_mentions > self.writes_accounted {
                footprint
                    .opaque
                    .push("unknown: a write whose collection is not a literal".to_string());
            }
        } else {
            let mut rebound = rebound;
            rebound.sort_unstable();
            footprint.opaque.push(format!(
                "unknown: `{}` is rebound inside the body",
                rebound.join("`, `")
            ));
        }
        footprint.effects = self.effects.into_iter().collect();
        if self.enqueue_mentions > self.enqueues_accounted
            || self.ambient.iter().any(|(name, ambient)| {
                matches!(ambient, Ambient::Enqueue) && self.locals.contains(name)
            })
            || footprint
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::QueuesJob { job: None }))
        {
            footprint
                .opaque
                .push("unknown: an enqueued job whose target cannot be followed".to_string());
        }
        footprint
    }
}

fn literal_arg(call: &CallExpr, at: usize) -> Option<String> {
    match call.args.get(at).map(|arg| arg.expr.as_ref()) {
        Some(Expr::Lit(swc_ecma_ast::Lit::Str(text))) => Some(text.value.to_string()),
        Some(Expr::Tpl(tpl)) if tpl.exprs.is_empty() => match tpl.quasis.as_slice() {
            [only] => only.cooked.as_ref().map(ToString::to_string),
            _ => None,
        },
        _ => None,
    }
}

impl Visit for BodyScan<'_> {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Expr(callee) = &call.callee {
            if let Expr::Ident(ident) = callee.as_ref() {
                let name = ident.sym.as_ref();
                let ambient = (!self.locals.contains(name))
                    .then(|| self.ambient.get(name).copied())
                    .flatten();
                match ambient {
                    Some(Ambient::Write(op)) => {
                        if let Some(collection) = literal_arg(call, 0) {
                            self.writes.insert(Write {
                                op,
                                collection,
                                via_job: None,
                            });
                            self.writes_accounted = self.writes_accounted.saturating_add(1);
                        }
                    }
                    Some(Ambient::SendEmail) => {
                        self.effects.insert(Effect::SendsEmail);
                    }
                    Some(Ambient::Enqueue) => {
                        self.enqueues_accounted = self.enqueues_accounted.saturating_add(1);
                        self.effects.insert(Effect::QueuesJob {
                            job: literal_arg(call, 0),
                        });
                    }
                    Some(Ambient::Fetch) => {
                        self.effects.insert(Effect::CallsNetwork);
                    }
                    Some(Ambient::Broadcast) => {
                        self.effects.insert(Effect::Broadcasts {
                            topic: literal_arg(call, 0),
                        });
                    }
                    None => {}
                }
            }
            if let Some(root) = call_root(callee) {
                self.call_roots.insert(root);
            }
        }
        call.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        let name = ident.sym.as_ref();
        if !self.locals.contains(name) && matches!(self.ambient.get(name), Some(Ambient::Write(_)))
        {
            self.write_mentions = self.write_mentions.saturating_add(1);
        }
        if !self.locals.contains(name) && matches!(self.ambient.get(name), Some(Ambient::Enqueue)) {
            self.enqueue_mentions = self.enqueue_mentions.saturating_add(1);
        }
        // Every reference counts as a call: a function handed to `map`, stored
        // in a value or called through `?.` runs as surely as one called by
        // name, and following too much is only slower — missing one is a lie.
        self.call_roots.insert(name.to_string());
    }

    // `form.append(…)` and `{ remove: 1 }` name a property, not the ambient
    // write; they must not count as unaccounted mentions.
    fn visit_member_prop(&mut self, prop: &MemberProp) {
        if let MemberProp::Computed(computed) = prop {
            computed.visit_with(self);
        }
    }

    fn visit_prop_name(&mut self, name: &PropName) {
        if let PropName::Computed(computed) = name {
            computed.visit_with(self);
        }
    }

    // A type annotation names a type, not a value that can run.
    fn visit_ts_type(&mut self, _: &swc_ecma_ast::TsType) {}

    // `<Child />` renders a component; it does not call it from this body, and
    // the child's own handlers are reported under the child.
    fn visit_jsx_element_name(&mut self, _: &swc_ecma_ast::JSXElementName) {}
}

/// The identifier a call is rooted at: `save()` → `save`, `db.save()` → `db`.
fn call_root(callee: &Expr) -> Option<String> {
    match callee {
        Expr::Ident(ident) => Some(ident.sym.to_string()),
        Expr::Member(MemberExpr { obj, .. }) => call_root(obj),
        Expr::Paren(paren) => call_root(&paren.expr),
        _ => None,
    }
}

/// Every name the body binds itself: `const x`, `let [a, b]`, `function f`,
/// closure parameters. A call to one of these is local, and its body is part
/// of the scan.
#[derive(Default)]
struct LocalScan {
    names: BTreeSet<String>,
}

impl LocalScan {
    fn bind_pat(&mut self, pat: &Pat) {
        match pat {
            Pat::Ident(ident) => {
                self.names.insert(ident.id.sym.to_string());
            }
            Pat::Array(array) => array
                .elems
                .iter()
                .flatten()
                .for_each(|el| self.bind_pat(el)),
            Pat::Object(object) => {
                for prop in &object.props {
                    match prop {
                        swc_ecma_ast::ObjectPatProp::KeyValue(kv) => self.bind_pat(&kv.value),
                        swc_ecma_ast::ObjectPatProp::Assign(assign) => {
                            self.names.insert(assign.key.sym.to_string());
                        }
                        swc_ecma_ast::ObjectPatProp::Rest(rest) => self.bind_pat(&rest.arg),
                    }
                }
            }
            Pat::Rest(rest) => self.bind_pat(&rest.arg),
            Pat::Assign(assign) => self.bind_pat(&assign.left),
            _ => {}
        }
    }
}

impl Visit for LocalScan {
    fn visit_var_declarator(&mut self, declarator: &VarDeclarator) {
        self.bind_pat(&declarator.name);
        declarator.visit_children_with(self);
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        if let Stmt::Decl(Decl::Fn(function)) = stmt {
            self.names.insert(function.ident.sym.to_string());
        }
        stmt.visit_children_with(self);
    }

    fn visit_param(&mut self, param: &swc_ecma_ast::Param) {
        self.bind_pat(&param.pat);
        param.visit_children_with(self);
    }

    fn visit_arrow_expr(&mut self, arrow: &swc_ecma_ast::ArrowExpr) {
        for pat in &arrow.params {
            self.bind_pat(pat);
        }
        arrow.visit_children_with(self);
    }

    fn visit_catch_clause(&mut self, clause: &swc_ecma_ast::CatchClause) {
        if let Some(param) = &clause.param {
            self.bind_pat(param);
        }
        clause.visit_children_with(self);
    }

    fn visit_fn_expr(&mut self, function: &swc_ecma_ast::FnExpr) {
        if let Some(ident) = &function.ident {
            self.names.insert(ident.sym.to_string());
        }
        function.visit_children_with(self);
    }
}

// ── Drift ────────────────────────────────────────────────────────────────────

/// One block of a document: its heading, and its entries keyed so the same
/// entry can be found in another version.
struct Block {
    heading: String,
    /// Column names, for a table.
    columns: Vec<String>,
    /// `(key, cells)` for table rows, `(line, [])` for anything else.
    entries: Vec<(String, Vec<String>)>,
}

fn blocks(text: &str) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut current = Block {
        heading: String::new(),
        columns: Vec::new(),
        entries: Vec::new(),
    };
    for raw in text.lines() {
        let line = raw.trim_end();
        if let Some(heading) = line.strip_prefix("## ") {
            out.push(std::mem::replace(
                &mut current,
                Block {
                    heading: heading.to_string(),
                    columns: Vec::new(),
                    entries: Vec::new(),
                },
            ));
            continue;
        }
        if line.is_empty() || line.starts_with("|---") {
            continue;
        }
        if let Some(row) = line.strip_prefix('|') {
            let cells: Vec<String> = row
                .trim_end_matches('|')
                .split(" | ")
                .map(|cell| cell.trim().to_string())
                .collect();
            if current.columns.is_empty() {
                current.columns = cells;
            } else {
                let key = cells.first().cloned().unwrap_or_default();
                current.entries.push((key, cells));
            }
            continue;
        }
        // A promise keeps its identity across verdicts — `- **kept** · never:
        // X` and `- **BROKEN** · never: X — why` are one entry that changed —
        // so a broken promise reads as `kept → BROKEN`, not as two lines.
        if let Some((verdict, rest)) = line
            .strip_prefix("- **")
            .and_then(|line| line.split_once("** · "))
        {
            let (promise, why) = rest.split_once(" — ").unwrap_or((rest, ""));
            let verdict = if why.is_empty() {
                verdict.to_string()
            } else {
                format!("{verdict} — {why}")
            };
            if current.columns.is_empty() {
                current.columns = vec!["Promise".to_string(), "Verdict".to_string()];
            }
            current
                .entries
                .push((promise.to_string(), vec![promise.to_string(), verdict]));
            continue;
        }
        current.entries.push((line.to_string(), Vec::new()));
    }
    out.push(current);
    out
}

/// What `--check` reports when the committed file and the derivation differ.
///
/// One line per entry that appeared, disappeared or changed, by section; a
/// changed table row is reported cell by cell, `was → now`. Empty when they
/// agree.
#[must_use]
pub fn drift(committed: &str, derived: &str) -> Vec<String> {
    let normalize = |text: &str| -> Vec<String> {
        text.lines()
            .map(|line| line.trim_end().to_string())
            .collect()
    };
    if normalize(committed) == normalize(derived) {
        return Vec::new();
    }
    let old = blocks(committed);
    let new = blocks(derived);
    let mut lines = Vec::new();

    let headings: Vec<&str> = {
        let mut seen = Vec::new();
        for block in new.iter().chain(old.iter()) {
            if !seen.contains(&block.heading.as_str()) {
                seen.push(block.heading.as_str());
            }
        }
        seen
    };
    for heading in headings {
        let label = if heading.is_empty() {
            "Introduction"
        } else {
            heading
        };
        let before = old.iter().find(|block| block.heading == heading);
        let after = new.iter().find(|block| block.heading == heading);
        let empty = Vec::new();
        let before_entries = before.map_or(&empty, |block| &block.entries);
        let after_entries = after.map_or(&empty, |block| &block.entries);
        let columns = after
            .filter(|block| !block.columns.is_empty())
            .or(before)
            .map(|block| block.columns.clone())
            .unwrap_or_default();

        for (key, cells) in after_entries {
            match before_entries.iter().find(|(old_key, _)| old_key == key) {
                None => lines.push(format!("+ {label} · {}", entry_text(key, cells, &columns))),
                Some((_, old_cells)) if old_cells != cells => {
                    for (index, cell) in cells.iter().enumerate().skip(1) {
                        let was = old_cells.get(index).map_or("", String::as_str);
                        if was != cell {
                            let column = columns.get(index).map_or("", String::as_str);
                            lines.push(format!("~ {label} · {key} · {column}: {was} → {cell}"));
                        }
                    }
                }
                Some(_) => {}
            }
        }
        for (key, cells) in before_entries {
            if !after_entries.iter().any(|(new_key, _)| new_key == key) {
                lines.push(format!("- {label} · {}", entry_text(key, cells, &columns)));
            }
        }
    }
    if lines.is_empty() {
        lines.push("~ the same entries, in a different order".to_string());
    }
    lines
}

fn entry_text(key: &str, cells: &[String], columns: &[String]) -> String {
    if cells.is_empty() {
        return key.to_string();
    }
    let rest: Vec<String> = cells
        .iter()
        .enumerate()
        .skip(1)
        .map(|(index, cell)| {
            let column = columns.get(index).map_or("", String::as_str);
            format!("{column}: {cell}")
        })
        .collect();
    format!("{key} · {}", rest.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::schema::{PartitionTopicSpec, RouteActionEntry, TierCNode};
    use std::path::Path;

    fn parse(spec: &str, source: &str) -> ParsedModule {
        crate::runtime::eval::expr::parse_module(source, Path::new(spec)).expect("fixture parses")
    }

    fn route(pattern: &str) -> RouteManifest {
        RouteManifest {
            route: pattern.to_string(),
            shell: HtmlShell {
                doctype_and_head: String::new(),
                body_open: String::new(),
                body_close: String::new(),
                shim_script: String::new(),
            },
            tier_a_root: Vec::new(),
            tier_b: Vec::new(),
            tier_c: Vec::new(),
            shared_slot_topics: Vec::new(),
            auth: RouteAuth::Public,
            shared_slot_partitions: Vec::new(),
            shared_slot_sources: Vec::new(),
            shared_slot_columns: BTreeMap::new(),
            react: Default::default(),
            action_ids: Vec::new(),
            handler_ids: Vec::new(),
            layout_chain: Vec::new(),
            error_component: None,
            loading_component: None,
            metadata: Default::default(),
            dynamic_metadata: None,
        }
    }

    fn collection(partition_by: Option<&str>, edit: EditRule) -> crate::forge::CollectionDecl {
        let mut value = serde_json::json!({ "fields": { "body": "text", "owner": "text" } });
        if let Some(column) = partition_by {
            value["partition_by"] = serde_json::json!(column);
        }
        let mut decl: crate::forge::CollectionDecl =
            serde_json::from_value(value).expect("fixture collection");
        decl.edit = edit;
        decl
    }

    fn partition(collection: &str, column: &str, key: PartitionKeySource) -> PartitionTopicSpec {
        PartitionTopicSpec {
            binding: collection.into(),
            collection: collection.into(),
            column: column.into(),
            key,
        }
    }

    fn action_on(name: &str) -> RouteActionEntry {
        RouteActionEntry {
            name: name.into(),
            action_id: 1,
        }
    }

    /// A small app: routes, collections, modules and how they import.
    #[derive(Default)]
    struct App {
        routes: HashMap<String, RouteManifest>,
        forge: BTreeMap<String, crate::forge::CollectionDecl>,
        webhooks: BTreeMap<String, crate::webhook::WebhookDecl>,
        jobs: Option<crate::jobs::JobsDecl>,
        modules: Vec<(String, ParsedModule)>,
        imports: BTreeMap<String, BTreeMap<String, String>>,
        route_modules: BTreeMap<String, Vec<String>>,
        promises: Vec<String>,
        uploads: BTreeMap<String, crate::upload::UploadDecl>,
    }

    impl App {
        fn module(&mut self, spec: &str, source: &str) -> &mut Self {
            self.modules.push((spec.to_string(), parse(spec, source)));
            self
        }

        fn import(&mut self, from: &str, source: &str, to: &str) -> &mut Self {
            self.imports
                .entry(from.into())
                .or_default()
                .insert(source.into(), to.into());
            self
        }

        fn page(&mut self, pattern: &str, page: RouteManifest, modules: &[&str]) -> &mut Self {
            self.routes.insert(pattern.into(), page);
            self.route_modules.insert(
                pattern.into(),
                modules.iter().map(|spec| (*spec).to_string()).collect(),
            );
            self
        }

        fn derive(&self) -> Exposure {
            let sources = BTreeMap::new();
            let auth = crate::auth::AuthDeclaration::default();
            let promises: Vec<Promise> = self
                .promises
                .iter()
                .map(|text| Promise::parse(text).expect("fixture promise parses"))
                .collect();
            let decls = Declarations {
                forge: &self.forge,
                sources: &sources,
                auth: &auth,
                uploads: &self.uploads,
                email: None,
                webhooks: &self.webhooks,
                jobs: self.jobs.as_ref(),
                promises: &promises,
            };
            let project = Project {
                modules: self
                    .modules
                    .iter()
                    .map(|(spec, module)| (spec.as_str(), module))
                    .collect(),
                imports: self.imports.clone(),
                route_modules: self.route_modules.clone(),
            };
            Exposure::derive(&self.routes, &decls, &project)
        }

        fn action(&self, name: &str) -> ActionExposure {
            self.derive()
                .actions
                .into_iter()
                .find(|action| action.name == name)
                .expect("fixture declares the action")
        }
    }

    const NOTES_ACTION: &str = r#"
        import { action } from "albedo";
        export const add_note = action(({ form }) => append("notes", { body: form.body }));
        export default function Page() { return <main />; }
    "#;

    fn footprint_of(source: &str, action: &str) -> WriteFootprint {
        let mut app = App::default();
        app.module("routes/page.tsx", source);
        app.action(action).footprint
    }

    // ── the falsifiers v0 was built on ──────────────────────────────────────

    /// A page that reads its rows by identity and the same page reading the
    /// whole collection must derive different documents, and the difference
    /// must be the sentence that says who reads what.
    #[test]
    fn widening_a_read_from_owner_to_whole_collection_changes_the_document() {
        let mut app = App::default();
        app.forge
            .insert("notes".into(), collection(Some("owner"), EditRule::Author));
        let mut owned = route("/notes");
        owned.auth = RouteAuth::Required;
        owned.shared_slot_partitions =
            vec![partition("notes", "owner", PartitionKeySource::Identity)];
        app.page("/notes", owned.clone(), &[]);
        let before = app.derive().to_markdown();

        let mut widened = owned;
        widened.shared_slot_partitions.clear();
        widened.shared_slot_topics = vec!["notes".into()];
        app.page("/notes", widened, &[]);
        let after = app.derive();

        let changed = drift(&before, &after.to_markdown());
        assert!(
            changed.iter().any(|line| line
                .starts_with("~ Data · `notes` · Who can read its rows:")
                && line.contains("every row")),
            "{changed:#?}"
        );
        assert!(after.notices.iter().any(|notice| matches!(
            notice,
            Notice::WholeCollectionBehindGate { collection, .. } if collection == "notes"
        )));
    }

    /// Two derivations of one build are byte-identical, whatever order the
    /// manifest's `HashMap` yields routes in.
    #[test]
    fn the_document_is_byte_stable() {
        let build = || {
            let mut app = App::default();
            app.forge
                .insert("notes".into(), collection(None, EditRule::Author));
            for pattern in ["/z", "/a", "/m/[id]", "/b"] {
                let mut page = route(pattern);
                page.shared_slot_topics = vec!["notes".into()];
                app.page(pattern, page, &["routes/z.tsx"]);
            }
            app.module("routes/z.tsx", NOTES_ACTION);
            app.derive().to_markdown()
        };
        let first = build();
        for _ in 0..8 {
            assert_eq!(first, build());
        }
        assert!(first.find("`/a`").unwrap() < first.find("`/z`").unwrap());
    }

    #[test]
    fn a_write_is_derived_only_when_its_collection_is_a_literal() {
        let footprint = footprint_of(NOTES_ACTION, "add_note");
        assert_eq!(footprint.writes.len(), 1);
        assert_eq!(footprint.writes[0].collection, "notes");
        assert!(footprint.is_complete(), "{footprint:#?}");

        let computed = footprint_of(
            r#"
            import { action } from "albedo";
            export const put = action(({ form }) => append(form.kind, { body: form.body }));
            "#,
            "put",
        );
        assert!(computed.writes.is_empty());
        assert!(
            computed.opaque[0].contains("not a literal"),
            "{computed:#?}"
        );
    }

    #[test]
    fn an_aliased_write_is_not_presented_as_no_write() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            export const sneaky = action(({ form }) => { const w = append; w("notes", form); });
            "#,
            "sneaky",
        );
        assert!(!footprint.is_complete(), "{footprint:#?}");
    }

    #[test]
    fn a_property_named_like_a_write_is_not_a_write() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            export const tidy = action(({ form }) => {
                const params = new URLSearchParams();
                params.append("q", form.q);
                const flags = { remove: true, update: false };
                return update("notes", 1, { body: params.toString(), flags: JSON.stringify(flags) });
            });
            "#,
            "tidy",
        );
        assert_eq!(footprint.writes.len(), 1);
        assert_eq!(footprint.writes[0].op, WriteOp::Update);
        assert!(footprint.is_complete(), "{footprint:#?}");
    }

    #[test]
    fn email_jobs_network_and_broadcasts_are_listed() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            export const ping = action(async ({ form }) => {
                await fetch("https://example.com");
                sendEmail({ to: form.to, subject: "hi", text: "x" });
                enqueue("digest", {});
                broadcast("pings", 1);
            });
            "#,
            "ping",
        );
        assert_eq!(
            footprint.effects,
            vec![
                Effect::SendsEmail,
                Effect::QueuesJob {
                    job: Some("digest".into())
                },
                Effect::CallsNetwork,
                Effect::Broadcasts {
                    topic: Some("pings".into())
                },
            ]
        );
    }

    #[test]
    fn an_action_on_two_gated_routes_needs_both_gates() {
        let mut app = App::default();
        for (pattern, auth) in [
            ("/a", RouteAuth::Roles(vec!["hr".into()])),
            ("/b", RouteAuth::Required),
            ("/c", RouteAuth::Roles(vec!["payroll".into()])),
        ] {
            let mut page = route(pattern);
            page.auth = auth;
            page.action_ids = vec![action_on("add_note")];
            app.page(pattern, page, &[]);
        }
        app.module("routes/a.tsx", NOTES_ACTION);
        assert_eq!(
            app.action("add_note").gate.phrase(),
            "users with the `hr` role, and also users with the `payroll` role"
        );
    }

    /// v1 listed who may read a file back and not who may send one: a public
    /// bucket takes files from strangers, which is the line that matters.
    #[test]
    fn uploads_say_who_may_send_files() {
        let mut app = App::default();
        for (name, rule) in [("avatars", "owner"), ("gallery", "public")] {
            app.uploads.insert(
                name.into(),
                serde_json::from_value(serde_json::json!({
                    "accept": ["image/*"], "maxBytes": "5mb", "read": rule
                }))
                .expect("fixture bucket"),
            );
        }
        let doc = app.derive().to_markdown();
        assert!(
            doc.contains("`avatars` (uploaded by signed-in users, read back by the user who uploaded it; image/*, up to 5mb)"),
            "{doc}"
        );
        assert!(
            doc.contains("`gallery` (uploaded by **anyone, signed in or not**, read back by anyone with the link; image/*, up to 5mb)"),
            "{doc}"
        );
    }

    #[test]
    fn the_fields_a_page_receives_are_stated() {
        let mut app = App::default();
        app.forge
            .insert("waitlist".into(), collection(None, EditRule::Author));
        let mut counted = route("/count");
        counted.shared_slot_topics = vec!["waitlist".into()];
        counted
            .shared_slot_columns
            .insert("waitlist".into(), vec!["id".into()]);
        let mut whole = route("/all");
        whole.shared_slot_topics = vec!["waitlist".into()];
        app.page("/count", counted, &[]).page("/all", whole, &[]);
        let doc = app.derive().to_markdown();
        assert!(doc.contains("`waitlist`: every row — sends `id`"), "{doc}");
        assert!(
            doc.contains("`waitlist`: every row — sends every field"),
            "{doc}"
        );
    }

    // ── what the v0 self-review found ───────────────────────────────────────

    /// v0 printed "none" for every page without an island, while each one
    /// loaded three runtime scripts. The column must say what the HTML loads.
    #[test]
    fn the_javascript_column_is_read_off_the_shell() {
        let mut app = App::default();
        let mut page = route("/sign-in");
        page.shell.shim_script = "<script type=\"module\" src=\"/_albedo/runtime.js\"></script>\
            <script type=\"module\" async src=\"/_albedo/wt-bootstrap.js\" data-x=\"1\"></script>\
            <script src=\"/_albedo/link-forms.js\" defer></script>"
            .into();
        let mut island = route("/");
        island.tier_c = vec![TierCNode {
            component_id: "Counter".into(),
            component_key: None,
            placeholder_id: String::new(),
            bundle_path: String::new(),
            initial_props: serde_json::Value::Null,
            hydration_mode: crate::manifest::schema::HydrationMode::OnIdle,
            position: crate::manifest::schema::DomPosition {
                parent_placeholder: None,
                slot: String::new(),
                order: 0,
            },
            side_effects: false,
            dynamic_prop_keys: Vec::new(),
        }];
        app.page("/sign-in", page, &[])
            .page("/", island, &[])
            .page("/about", route("/about"), &[]);
        let exposure = app.derive();
        assert_eq!(
            exposure
                .pages
                .iter()
                .find(|p| p.route == "/sign-in")
                .unwrap()
                .runtime,
            vec!["link-forms.js", "runtime.js", "wt-bootstrap.js"]
        );
        let doc = exposure.to_markdown();
        assert!(
            doc.contains("runtime `link-forms.js`, `runtime.js`, `wt-bootstrap.js`"),
            "{doc}"
        );
        // T-0147 · a page with a hydrating island also loads its route-entry owner.
        assert_eq!(
            exposure
                .pages
                .iter()
                .find(|p| p.route == "/")
                .unwrap()
                .runtime,
            vec!["island-roots.js"]
        );
        assert!(
            doc.contains(
                "| `/` | anyone | nothing | island `Counter`<br>runtime `island-roots.js` |"
            ),
            "{doc}"
        );
        assert!(
            doc.contains("| `/about` | anyone | nothing | none |"),
            "{doc}"
        );
    }

    /// A helper the action calls — declared in the module, or imported from
    /// another one — is read, and its writes are the action's.
    #[test]
    fn helpers_are_followed_across_modules() {
        let mut app = App::default();
        app.module(
            "routes/notes.tsx",
            r#"
            import { action } from "albedo";
            import { saveNote } from "../lib/notes";
            function audit(x) { return append("audit", x); }
            export const add = action(({ form }) => { audit(form); return saveNote(form.body.trim()); });
            "#,
        )
        .module(
            "lib/notes.ts",
            r#"
            export function saveNote(body) { return stamp(body); }
            function stamp(body) { return append("notes", { body }); }
            "#,
        )
        .import("routes/notes.tsx", "../lib/notes", "lib/notes.ts");
        let footprint = app.action("add").footprint;
        let written: Vec<&str> = footprint
            .writes
            .iter()
            .map(|w| w.collection.as_str())
            .collect();
        assert_eq!(written, vec!["audit", "notes"]);
        assert!(footprint.is_complete(), "{footprint:#?}");
    }

    /// T-0110 · `document.title = …` made every promise unproven. The browser's
    /// `document` is no write; the global objects stay gaps, and a module that
    /// declares its own `document` is read like any other declaration.
    #[test]
    fn the_browser_document_is_no_write_but_a_declared_one_is_followed() {
        let body = |inner: &str, module: &str| {
            footprint_of(
                &format!(
                    r#"
                    import {{ action }} from "albedo";
                    {module}
                    export const go = action(({{ form }}) => {{ {inner} }});
                    "#
                ),
                "go",
            )
        };

        let title = body("document.title = form.name;", "");
        assert!(title.is_complete(), "{title:#?}");
        assert!(title.writes.is_empty(), "{title:#?}");

        for global in ["window", "globalThis", "self"] {
            let reached = body(&format!("{global}.append('notes', form);"), "");
            assert!(!reached.is_complete(), "{global}: {reached:#?}");
        }

        let own = body(
            "document.save(form);",
            "const document = { save(x) { return append('notes', x); } };",
        );
        let written: Vec<&str> = own.writes.iter().map(|w| w.collection.as_str()).collect();
        assert_eq!(written, vec!["notes"], "{own:#?}");
    }

    #[test]
    fn review_document_calls_respect_module_bindings_and_unknown_globals() {
        let browser = footprint_of(
            "import { action } from 'albedo';
export const go = action(() => { document.querySelector('title').textContent = 'Updated'; });
",
            "go",
        );
        assert!(browser.is_complete(), "{browser:#?}");
        assert!(browser.writes.is_empty(), "{browser:#?}");

        for binding in [
            "function document(x) { return append('notes', x); }",
            "const document = x => append('notes', x);",
            "import { append as document } from 'albedo/jobs';",
        ] {
            let footprint = footprint_of(
                &format!(
                    "import {{ action }} from 'albedo'; {binding} export const go = action(({{ form }}) => document('notes', form));"
                ),
                "go",
            );
            assert_eq!(footprint.writes.len(), 1, "{binding}: {footprint:#?}");
            assert_eq!(footprint.writes[0].collection, "notes");
            assert!(footprint.is_complete(), "{binding}: {footprint:#?}");
        }

        let mut app = App::default();
        app.module(
            "routes/page.tsx",
            "import { action } from 'albedo'; import { save as document } from '../lib/save'; export const go = action(({ form }) => document(form));",
        )
        .module("lib/save.ts", "export function save(x) { return append('notes', x); }")
        .import("routes/page.tsx", "../lib/save", "lib/save.ts");
        let imported = app.action("go").footprint;
        assert_eq!(imported.writes.len(), 1, "{imported:#?}");
        assert_eq!(imported.writes[0].collection, "notes");
        assert!(imported.is_complete(), "{imported:#?}");

        let package = footprint_of(
            "import { action } from 'albedo'; import document from 'unread-package'; export const go = action(({ form }) => document.save(form));",
            "go",
        );
        assert!(!package.is_complete(), "{package:#?}");
        assert_eq!(package.through.len(), 1, "{package:#?}");
        assert_eq!(package.through[0].call, "document");
        assert_eq!(
            package.through[0].package.as_deref(),
            Some("unread-package")
        );

        for global in ["window", "self", "globalThis"] {
            let footprint = footprint_of(
                &format!(
                    "import {{ action }} from 'albedo'; export const go = action(({{ form }}) => {global}['append']('notes', form));"
                ),
                "go",
            );
            assert!(!footprint.is_complete(), "{global}: {footprint:#?}");
            assert!(
                footprint.through.iter().any(|gap| gap.call == global),
                "{global}: {footprint:#?}"
            );
        }
    }

    #[test]
    fn review_document_object_destructured_module_binding_is_followed_or_unproven() {
        let footprint = footprint_of(
            "import { action } from 'albedo'; const { document } = { document: x => append('notes', x) }; export const go = action(() => document({ body: 'changed' }));",
            "go",
        );
        assert!(
            footprint
                .writes
                .iter()
                .any(|write| write.collection == "notes")
                || !footprint.is_complete(),
            "{footprint:#?}"
        );
    }

    #[test]
    fn review_document_array_destructured_module_binding_is_followed_or_unproven() {
        let footprint = footprint_of(
            "import { action } from 'albedo'; const [document] = [x => append('notes', x)]; export const go = action(() => document({ body: 'changed' }));",
            "go",
        );
        assert!(
            footprint
                .writes
                .iter()
                .any(|write| write.collection == "notes")
                || !footprint.is_complete(),
            "{footprint:#?}"
        );
    }

    #[test]
    fn review_document_namespace_import_cannot_prove_a_false_write_promise() {
        let mut app = App::default();
        app.forge
            .insert("notes".into(), collection(None, EditRule::Anyone));
        app.promises.push("anyone writes notes".into());
        let mut page = route("/");
        page.action_ids = vec![action_on("go")];
        app.page("/", page, &["routes/page.tsx"])
            .module(
                "routes/page.tsx",
                "import { action } from 'albedo'; import * as document from '../lib/save'; export const go = action(() => document.save({ body: 'changed' }));",
            )
            .module(
                "lib/save.ts",
                "export function save(row) { return append('notes', row); }",
            )
            .import("routes/page.tsx", "../lib/save", "lib/save.ts");
        let exposure = app.derive();
        assert!(
            !exposure.promises[0].kept(),
            "the namespace import can write notes: {}",
            exposure.to_markdown()
        );
    }

    /// T-0110 · the hole was never `document`'s alone: a module could bind any
    /// harmless global's name through a form the parser keeps no binding for.
    #[test]
    fn no_harmless_global_can_be_rebound_to_hide_a_write() {
        for binding in [
            "import * as JSON from '../lib/save';",
            "const { JSON } = { JSON: { save: x => append('notes', x) } };",
            "const { inner: { JSON } } = { inner: { JSON: { save: x => append('notes', x) } } };",
            "const { a, ...JSON } = { save: x => append('notes', x) };",
            "const [JSON = { save: x => append('notes', x) }] = [];",
            "if (true) { var JSON = { save: x => append('notes', x) }; }",
        ] {
            let footprint = footprint_of(
                &format!(
                    "import {{ action }} from 'albedo'; {binding} export const go = action(() => JSON.save({{ body: 'x' }}));"
                ),
                "go",
            );
            assert!(
                !footprint.is_complete() || !footprint.writes.is_empty(),
                "{binding}: {footprint:#?}"
            );
        }
        let untouched = footprint_of(
            "import { action } from 'albedo'; const f = (JSON) => JSON; export const go = action(() => JSON.stringify({}));",
            "go",
        );
        assert!(untouched.is_complete(), "{untouched:#?}");
    }

    #[test]
    fn review_document_unresolved_import_and_nested_shadow_do_not_hide_writes() {
        let imported = footprint_of(
            "import { action } from 'albedo'; import document from '../missing'; export const go = action(() => document.save());",
            "go",
        );
        assert!(!imported.is_complete(), "{imported:#?}");
        assert!(
            imported.through.iter().any(|gap| gap.call == "document"),
            "{imported:#?}"
        );

        let shadowed = footprint_of(
            "import { action } from 'albedo'; function document(x) { return append('notes', x); } export const go = action(() => { [1].map(document => document); return document({ body: 'changed' }); });",
            "go",
        );
        assert!(shadowed.is_complete(), "{shadowed:#?}");
        assert_eq!(shadowed.writes.len(), 1, "{shadowed:#?}");
        assert_eq!(shadowed.writes[0].collection, "notes");
    }

    /// v0 skipped namespace imports and `globalThis` silently — the parser
    /// drops `import * as db`, so `db.save()` looked like nothing. Anything the
    /// derivation cannot follow is named.
    #[test]
    fn calls_that_cannot_be_followed_are_named_never_dropped() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            import * as db from "../lib/db";
            const api = { save(x) { return append("notes", x); } };
            export const go = action(({ form }) => {
                db.save(form);
                api.save(form);
                globalThis.append("notes", form);
                crypto.randomUUID();
                return JSON.stringify(form);
            });
            "#,
            "go",
        );
        let named: Vec<&str> = footprint.through.iter().map(|u| u.call.as_str()).collect();
        assert_eq!(named, vec!["db", "globalThis"]);
        // `api` is a module constant holding a method that appends: read as a
        // value, its write is found rather than merely named.
        assert_eq!(footprint.writes.len(), 1, "{footprint:#?}");
        assert_eq!(footprint.writes[0].collection, "notes");
        assert!(!footprint.is_complete());
    }

    /// Found attacking v1 for the verify brief: a helper passed as a callback
    /// is never called by name in the body, so a call-only scan missed its
    /// write. Passing a function is as good as calling it.
    #[test]
    fn a_helper_passed_as_a_callback_is_followed() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            function save(item: Item) { return append("items", item); }
            export const save_all = action(async ({ form }) => {
                const items: Item[] = JSON.parse(form.items);
                await Promise.all(items.map(save));
                const later = save?.bind(null);
                return items.length;
            });
            "#,
            "save_all",
        );
        let written: Vec<&str> = footprint
            .writes
            .iter()
            .map(|w| w.collection.as_str())
            .collect();
        assert_eq!(written, vec!["items"], "{footprint:#?}");
        assert!(
            footprint.is_complete(),
            "type names and `undefined`-style globals are not gaps: {footprint:#?}"
        );
    }

    /// Found attacking v1: an action enqueues a job that enqueues another job,
    /// and the second job's writes were not on the action.
    #[test]
    fn jobs_enqueued_by_jobs_reach_the_action() {
        let mut app = App::default();
        app.module(
            "jobs.ts",
            r#"
            import { job, enqueue, append } from "albedo/jobs";
            export const first = job({}, async () => { enqueue("second", {}); });
            export const second = job({}, async () => { append("audit", { at: 1 }); enqueue("first", {}); });
            "#,
        )
        .module(
            "routes/index.tsx",
            r#"
            import { action } from "albedo";
            export const kick = action(() => enqueue("first", {}));
            "#,
        );
        let job = |name: &str| crate::jobs::JobDecl {
            name: name.into(),
            schedule: None,
            schedule_source: None,
            fan_out: None,
            max_attempts: 1,
            timeout: std::time::Duration::from_secs(1),
        };
        app.jobs = Some(crate::jobs::JobsDecl {
            entry: "jobs.ts".into(),
            jobs: vec![job("first"), job("second")],
        });
        let kick = app.action("kick");
        assert!(
            kick.footprint
                .writes
                .iter()
                .any(|w| w.collection == "audit"),
            "a cycle of jobs must terminate and still carry the inner write: {:#?}",
            kick.footprint
        );
    }

    /// A layout is not a route file, so an action it declares is ungated — and
    /// every page under the layout renders it. The notice must name them.
    #[test]
    fn a_layout_action_names_every_gated_page_under_it() {
        let mut app = App::default();
        for (pattern, auth) in [
            ("/admin", RouteAuth::Required),
            ("/admin/users", RouteAuth::Roles(vec!["admin".into()])),
        ] {
            let mut page = route(pattern);
            page.auth = auth;
            app.page(
                pattern,
                page,
                &["routes/admin/layout.tsx", "routes/admin/index.tsx"],
            );
        }
        app.module(
            "routes/admin/layout.tsx",
            r#"
            import { action } from "albedo";
            export const purge = action(({ form }) => remove("users", Number(form.id)));
            export default function Layout({ children }) { return <div>{children}</div>; }
            "#,
        );
        let exposure = app.derive();
        let purge = exposure.actions.iter().find(|a| a.name == "purge").unwrap();
        assert_eq!(purge.rendered_on, vec!["/admin", "/admin/users"]);
        assert!(purge.gate.admits_anyone());
        let doc = exposure.to_markdown();
        assert!(
            doc.contains("`purge` is declared in `routes/admin/layout.tsx`, which `/admin` (open to signed-in users), `/admin/users` (open to users with the `admin` role) imports but does not render"),
            "{doc}"
        );
    }

    /// A helper imported as a module's default export — an anonymous arrow — is
    /// followed like a named one.
    #[test]
    fn a_default_exported_helper_is_followed() {
        let mut app = App::default();
        app.module(
            "routes/index.tsx",
            r#"
            import { action } from "albedo";
            import record from "../lib/record";
            export const go = action(({ form }) => record(form));
            "#,
        )
        .module(
            "lib/record.ts",
            "export default (row) => append(\"audit\", row);",
        )
        .import("routes/index.tsx", "../lib/record", "lib/record.ts");
        let footprint = app.action("go").footprint;
        assert_eq!(footprint.writes.len(), 1, "{footprint:#?}");
        assert_eq!(footprint.writes[0].collection, "audit");
        assert!(footprint.is_complete(), "{footprint:#?}");
    }

    /// v1's subtrctn run named `plans()`, `countries()` and `GSTIN_ALPHABET()`
    /// as calls it could not follow — they are arrays and strings, and
    /// `plans.find(…)` calls a built-in. Plain data is not a gap.
    #[test]
    fn method_calls_on_plain_data_are_not_gaps() {
        let mut app = App::default();
        app.module(
            "routes/buy.tsx",
            r#"
            import { action } from "albedo";
            import { plans, service } from "../plans";
            const ALPHABET = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
            export const buy = action(({ form }) => {
                const plan = plans.find((p) => p.id === form.plan);
                const ok = ALPHABET.indexOf(form.code[0]) >= 0;
                service.record(plan);
                return ok;
            });
            "#,
        )
        .module(
            "plans.ts",
            r#"
            export const plans = [{ id: "pro", price: 59, features: ["a", "b"] }];
            export const service = makeService();
            function makeService() { return { record(plan) { return append("orders", plan); } }; }
            "#,
        )
        .import("routes/buy.tsx", "../plans", "plans.ts");
        let footprint = app.action("buy").footprint;
        assert!(footprint.is_complete(), "{footprint:#?}");
        let written: Vec<&str> = footprint
            .writes
            .iter()
            .map(|w| w.collection.as_str())
            .collect();
        assert_eq!(
            written,
            vec!["orders"],
            "a value built by a helper is followed into it"
        );
    }

    /// An ambient write imported under another name is still a write, and an
    /// `append` imported from a package is not one.
    #[test]
    fn ambient_writes_are_recognised_through_their_imports() {
        let aliased = footprint_of(
            r#"
            import { action } from "albedo";
            import { append as add } from "albedo/jobs";
            export const put = action(({ form }) => add("notes", form));
            "#,
            "put",
        );
        assert_eq!(aliased.writes.len(), 1, "{aliased:#?}");

        let package = footprint_of(
            r#"
            import { action } from "albedo";
            import { append } from "ramda";
            export const put = action(({ form }) => append(1, [2]));
            "#,
            "put",
        );
        // `ramda`'s `append` is not the ambient write — and, since T-0076's
        // review, not presumed harmless either: package code is unread, so
        // the call is a named gap rather than a silent pass.
        assert!(package.writes.is_empty(), "{package:#?}");
        assert_eq!(
            package
                .through
                .iter()
                .map(|gap| (gap.call.as_str(), gap.package.as_deref()))
                .collect::<Vec<_>>(),
            vec![("append", Some("ramda"))],
            "{package:#?}"
        );
    }

    /// The hole v0 found in ALBEDO (T-0075), stated with the page that renders
    /// the form, so the reader sees which gate they thought applied.
    #[test]
    fn a_component_action_names_the_gated_page_that_renders_it() {
        let mut app = App::default();
        app.forge
            .insert("feedback".into(), collection(None, EditRule::Author));
        let mut page = route("/notes");
        page.auth = RouteAuth::Required;
        app.page("/notes", page, &["routes/notes.tsx"])
            .module(
                "routes/notes.tsx",
                "import Composer from \"../components/Composer\";\nexport const auth = \"required\";\nexport default function Notes() { return <Composer />; }",
            )
            .module(
                "components/Composer.tsx",
                r#"
                import { action } from "albedo";
                export const leave_feedback = action(({ form }) => append("feedback", { message: form.message }));
                export default function Composer() { return <form />; }
                "#,
            )
            .import("routes/notes.tsx", "../components/Composer", "components/Composer.tsx");

        let exposure = app.derive();
        let action = exposure
            .actions
            .iter()
            .find(|a| a.name == "leave_feedback")
            .unwrap();
        assert!(action.gate.admits_anyone());
        assert_eq!(action.rendered_on, vec!["/notes"]);
        let doc = exposure.to_markdown();
        assert!(
            doc.contains("`leave_feedback` is declared in `components/Composer.tsx`, which `/notes` (open to signed-in users) imports but does not render"),
            "{doc}"
        );
        assert!(
            doc.contains("**anyone can run it**, signed in or not"),
            "{doc}"
        );
    }

    /// Writes say what the server will actually allow: an owned collection
    /// takes appends only from signed-in callers, as their own rows, and the
    /// change column names the actions that change rows.
    #[test]
    fn writes_state_what_the_server_allows() {
        let mut app = App::default();
        app.forge.insert(
            "profiles".into(),
            collection(Some("owner"), EditRule::Author),
        );
        app.forge
            .insert("guestbook".into(), collection(None, EditRule::Anyone));
        let mut account = route("/account");
        account.auth = RouteAuth::Required;
        account.shared_slot_partitions =
            vec![partition("profiles", "owner", PartitionKeySource::Identity)];
        let mut book = route("/guestbook");
        book.shared_slot_topics = vec!["guestbook".into()];
        book.action_ids = vec![action_on("save"), action_on("clear")];
        app.page("/account", account, &[])
            .page("/guestbook", book, &[])
            .module(
                "routes/guestbook.tsx",
                r#"
                import { action } from "albedo";
                export const save = action(({ form }) => append("profiles", { name: form.name }));
                export const clear = action(({ form }) => remove("guestbook", Number(form.id)));
                "#,
            );
        let doc = app.derive().to_markdown();
        assert!(
            doc.contains("appends to `profiles` (as the caller's own row; signed-in only)"),
            "{doc}"
        );
        assert!(doc.contains("removes from `guestbook` (any row)"), "{doc}");
        assert!(doc.contains("| `guestbook` | anyone: every row, on `/guestbook` | no one: nothing in this app adds rows | **any caller, any row**, through `clear` (anyone) |"), "{doc}");
    }

    /// An action that enqueues a job makes the job's writes; a webhook is an
    /// inbound door and is listed with its signature and principal.
    #[test]
    fn jobs_and_webhooks_are_part_of_the_exposure() {
        let mut app = App::default();
        app.forge
            .insert("digests".into(), collection(None, EditRule::Author));
        app.module(
            "jobs.ts",
            r#"
            import { job, append } from "albedo/jobs";
            export const digest = job({ schedule: "@daily" }, async () => { append("digests", { body: "x" }); });
            export const razorpay_event = job({}, async ({ payload }) => update("digests", 1, payload));
            "#,
        )
        .module(
            "routes/index.tsx",
            r#"
            import { action } from "albedo";
            export const kick = action(() => enqueue("digest", {}));
            "#,
        );
        let mut index = route("/");
        index.action_ids = vec![action_on("kick")];
        app.page("/", index, &[]);
        app.jobs = Some(crate::jobs::JobsDecl {
            entry: "jobs.ts".into(),
            jobs: vec![
                crate::jobs::JobDecl {
                    name: "digest".into(),
                    schedule: None,
                    schedule_source: Some("@daily".into()),
                    fan_out: None,
                    max_attempts: 1,
                    timeout: std::time::Duration::from_secs(1),
                },
                crate::jobs::JobDecl {
                    name: "razorpay_event".into(),
                    schedule: None,
                    schedule_source: None,
                    fan_out: None,
                    max_attempts: 1,
                    timeout: std::time::Duration::from_secs(1),
                },
            ],
        });
        app.webhooks.insert(
            "razorpay".into(),
            serde_json::from_value(serde_json::json!({
                "path": "/hooks/razorpay",
                "signature": "razorpay",
                "secret": { "env": "RAZORPAY_WEBHOOK_SECRET" },
                "job": "razorpay_event",
                "principal": "payload.notes.principal"
            }))
            .expect("fixture webhook"),
        );

        let exposure = app.derive();
        let kick = exposure.actions.iter().find(|a| a.name == "kick").unwrap();
        assert_eq!(kick.footprint.writes[0].via_job.as_deref(), Some("digest"));
        let doc = exposure.to_markdown();
        assert!(
            doc.contains("anyone may POST to `/hooks/razorpay`"),
            "{doc}"
        );
        assert!(doc.contains("valid `razorpay` signature"), "{doc}");
        assert!(
            doc.contains("| `digest` | schedule `@daily`<br>action `kick` |"),
            "{doc}"
        );
        assert!(
            doc.contains("appends to `digests` through job `digest`"),
            "{doc}"
        );
    }

    // ── promises ────────────────────────────────────────────────────────────

    #[test]
    fn promises_read_as_sentences() {
        let parsed = Promise::parse("signed-in users read every row of notes").unwrap();
        assert_eq!(
            (parsed.who, parsed.deed, parsed.object.as_str()),
            (Who::SignedIn, Deed::ReadsEveryRow, "notes")
        );
        let parsed = Promise::parse("role payroll changes `Payslips`").unwrap();
        assert_eq!(
            (parsed.who, parsed.deed, parsed.object.as_str()),
            (Who::Role("payroll".into()), Deed::Changes, "Payslips")
        );
        let parsed = Promise::parse("anyone adds to feedback").unwrap();
        assert_eq!(parsed.deed, Deed::AddsTo);
        let error = Promise::parse("strangers can see payments").unwrap_err();
        assert!(error.contains("anyone reads payments"), "{error}");
    }

    /// The demo the plan promises: an agent opens `guestbook` to everyone, and
    /// the owner's one sentence fails the build — with the reason.
    #[test]
    fn a_promise_breaks_when_an_edit_opens_rows_to_strangers() {
        let mut app = App::default();
        app.promises = vec!["anyone changes guestbook".into()];
        app.forge
            .insert("guestbook".into(), collection(None, EditRule::Author));
        let mut book = route("/guestbook");
        book.shared_slot_topics = vec!["guestbook".into()];
        book.action_ids = vec![action_on("clear")];
        app.page("/guestbook", book, &[]).module(
            "routes/guestbook.tsx",
            r#"
            import { action } from "albedo";
            export const clear = action(({ form }) => remove("guestbook", Number(form.id)));
            "#,
        );
        let held = app.derive();
        assert!(
            held.promises[0].kept(),
            "author-only rows: a stranger cannot change one"
        );

        app.forge
            .insert("guestbook".into(), collection(None, EditRule::Anyone));
        let broken = app.derive();
        assert!(!broken.promises[0].kept());
        let doc = broken.to_markdown();
        assert!(
            doc.contains("- **BROKEN** · never: anyone changes guestbook — `clear`, which anyone can run, removes from `guestbook`"),
            "{doc}"
        );
    }

    /// A promise is kept only by proof: a write the derivation cannot follow
    /// fails it, and so does a name that matches nothing.
    #[test]
    fn a_promise_the_derivation_cannot_prove_fails() {
        let mut app = App::default();
        app.promises = vec!["anyone writes notes".into(), "anyone reads paymnets".into()];
        app.forge
            .insert("notes".into(), collection(None, EditRule::Author));
        let mut page = route("/");
        page.action_ids = vec![action_on("go")];
        app.page("/", page, &[]).module(
            "routes/index.tsx",
            r#"
            import { action } from "albedo";
            import * as db from "../lib/db";
            export const go = action(({ form }) => db.save(form));
            "#,
        );
        let exposure = app.derive();
        assert!(
            matches!(&exposure.promises[0].verdict, Verdict::Unproven(why) if why[0].contains("through `db`"))
        );
        assert!(
            matches!(&exposure.promises[1].verdict, Verdict::Broken(why) if why[0].contains("no collection is named `paymnets`"))
        );
        assert_eq!(exposure.failed_promises().count(), 2);
    }

    /// Reads by identity are invisible to strangers; reads by URL are not.
    #[test]
    fn read_promises_follow_the_key() {
        let mut app = App::default();
        app.promises = vec![
            "anyone reads notes".into(),
            "signed-in users read every row of notes".into(),
            "anyone reads every row of rooms".into(),
        ];
        app.forge
            .insert("notes".into(), collection(Some("owner"), EditRule::Author));
        app.forge
            .insert("rooms".into(), collection(Some("room"), EditRule::Author));
        let mut mine = route("/mine");
        mine.shared_slot_partitions =
            vec![partition("notes", "owner", PartitionKeySource::Identity)];
        let mut room = route("/room/[id]");
        room.shared_slot_partitions = vec![partition(
            "rooms",
            "room",
            PartitionKeySource::RouteParam("id".into()),
        )];
        app.page("/mine", mine, &[]).page("/room/[id]", room, &[]);
        let exposure = app.derive();
        assert!(
            exposure.promises[0].kept(),
            "a stranger resolves no identity partition"
        );
        assert!(
            exposure.promises[1].kept(),
            "each user sees only their own rows"
        );
        assert!(
            !exposure.promises[2].kept(),
            "a room id in the URL is a credential anyone can type"
        );
    }

    #[test]
    fn review_nested_parameter_does_not_hide_an_outer_helper() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            function save() { append("audit", { body: "x" }); }
            export const go = action(() => {
                [1].map((save) => save);
                save();
            });
            "#,
            "go",
        );
        assert!(
            footprint
                .writes
                .iter()
                .any(|write| write.collection == "audit")
                || !footprint.is_complete(),
            "outer helper cannot disappear: {footprint:#?}"
        );
    }

    #[test]
    fn review_project_helper_named_like_a_global_is_not_dropped() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            function JSON() { append("audit", { body: "x" }); }
            export const go = action(() => JSON());
            "#,
            "go",
        );
        assert!(
            footprint
                .writes
                .iter()
                .any(|write| write.collection == "audit")
                || !footprint.is_complete(),
            "a project declaration shadows the global: {footprint:#?}"
        );
    }

    #[test]
    fn review_template_collection_uses_the_runtime_string() {
        let footprint = footprint_of(
            r#"import { action } from "albedo";
            export const go = action(() => append(`au\u0064it`, { body: "x" }));"#,
            "go",
        );
        assert_eq!(footprint.writes[0].collection, "audit", "{footprint:#?}");
    }

    fn queued_review_app(body: &str) -> App {
        let mut app = App::default();
        app.forge
            .insert("audit".into(), collection(None, EditRule::Anyone));
        app.promises.push("anyone writes audit".into());
        app.module("routes/index.tsx", &format!(
            "import {{ action }} from 'albedo'; export const go = action(({{ form }}) => {{ {body} }});"
        ));
        app.module(
            "jobs.ts",
            r#"
            import { job } from "albedo/jobs";
            export const record = job({}, () => append("audit", { body: "x" }));
            export const relay = job({}, ({ payload }) => enqueue(payload.job, {}));
        "#,
        );
        app.jobs = Some(crate::jobs::JobsDecl {
            entry: "jobs.ts".into(),
            jobs: ["record", "relay"]
                .into_iter()
                .map(|name| crate::jobs::JobDecl {
                    name: name.into(),
                    schedule: None,
                    schedule_source: None,
                    fan_out: None,
                    max_attempts: 1,
                    timeout: std::time::Duration::from_secs(1),
                })
                .collect(),
        });
        app
    }

    #[test]
    fn review_dynamic_enqueue_cannot_keep_a_write_promise() {
        let exposure = queued_review_app("enqueue(form.job, {});").derive();
        assert!(!exposure.promises[0].kept(), "{exposure:#?}");
    }

    #[test]
    fn review_aliased_enqueue_cannot_keep_a_write_promise() {
        let exposure = queued_review_app("const queue = enqueue; queue('record', {});").derive();
        assert!(!exposure.promises[0].kept(), "{exposure:#?}");
    }

    #[test]
    fn review_dynamic_enqueue_inside_a_job_cannot_keep_a_write_promise() {
        let exposure = queued_review_app("enqueue('relay', { job: 'record' });").derive();
        assert!(!exposure.promises[0].kept(), "{exposure:#?}");
    }

    #[test]
    fn review_nested_enqueue_binding_cannot_hide_the_outer_queue() {
        let exposure =
            queued_review_app("[1].map((enqueue) => enqueue); enqueue('record', {});").derive();
        assert!(!exposure.promises[0].kept(), "{exposure:#?}");
    }

    #[test]
    fn review_package_call_cannot_prove_a_write_promise() {
        let mut app = App::default();
        app.forge
            .insert("audit".into(), collection(None, EditRule::Anyone));
        app.promises.push("anyone writes audit".into());
        app.module(
            "routes/index.tsx",
            r#"
            import { action } from "albedo";
            import { record } from "opaque-package";
            export const go = action(() => record());
        "#,
        );
        let exposure = app.derive();
        assert!(!exposure.promises[0].kept(), "{exposure:#?}");
    }

    #[test]
    fn review_inline_server_handler_cannot_keep_a_write_promise() {
        let source = r#"
            export default function Page() {
                return <button onClick={() => remove("audit", 1)}>clear</button>;
            }
        "#;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("page.tsx"), source).unwrap();
        let compiled = crate::runtime::eval::CompiledProject::load_from_dir(dir.path()).unwrap();
        let proxy = compiled
            .handler_proxy_ids()
            .next()
            .expect("server handler registered");
        let slots = crate::runtime::eval::SessionSlotView::new(
            crate::runtime::session::SessionId::random(),
            std::sync::Arc::new(crate::runtime::slot_store::SlotStore::new()),
        );
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        let mut engine = crate::runtime::quickjs_engine::QuickJsEngine::new();
        engine.init(&BootstrapPayload::default()).unwrap();
        let collector = crate::forge::install_forge_write_collector();
        compiled
            .invoke_action_quickjs(
                &mut engine,
                &crate::ir::action::ActionEnvelope {
                    action_id: proxy,
                    event_kind: 0,
                    payload: Vec::new(),
                },
                &slots,
            )
            .expect("the runtime dispatches the handler");
        let writes = collector.take();
        assert!(
            writes.iter().any(|write| write.collection() == "audit"),
            "{writes:#?}"
        );

        let mut app = App::default();
        app.forge
            .insert("audit".into(), collection(None, EditRule::Anyone));
        app.promises.push("anyone writes audit".into());
        app.module("page.tsx", source)
            .page("/", route("/"), &["page.tsx"]);
        let exposure = app.derive();
        assert!(
            !exposure.promises[0].kept(),
            "runtime writes omitted: {exposure:#?}"
        );
    }

    #[test]
    fn review_job_chain_preserves_scheduled_principal_provenance() {
        let mut app = queued_review_app("");
        app.modules.retain(|(spec, _)| spec != "jobs.ts");
        app.module("jobs.ts", r#"
            import { job } from "albedo/jobs";
            export const relay = job({ schedule: "@daily", over: "users" }, () => enqueue("record", {}));
            export const record = job({}, () => append("audit", {}));
        "#);
        let relay = app
            .jobs
            .as_mut()
            .unwrap()
            .jobs
            .iter_mut()
            .find(|job| job.name == "relay")
            .unwrap();
        relay.schedule_source = Some("@daily".into());
        relay.fan_out = Some(crate::jobs::FanOut::Users);
        let exposure = app.derive();
        let record = exposure
            .jobs
            .iter()
            .find(|job| job.name == "record")
            .unwrap();
        assert!(runs_for_phrase(record).contains("each user"), "{record:#?}");
    }

    #[test]
    fn review_webhook_without_principal_keeps_anonymous_job_provenance() {
        for principal in [None, Some("payload.notes.principal")] {
            let mut app = queued_review_app("");
            app.modules.retain(|(spec, _)| spec != "jobs.ts");
            app.module(
                "jobs.ts",
                r#"
                import { job } from "albedo/jobs";
                export const relay = job({}, () => enqueue("record", {}));
                export const record = job({}, () => enqueue("relay", {}));
            "#,
            );
            let mut hook = serde_json::json!({
                "path": "/hooks/record",
                "signature": "razorpay",
                "secret": { "env": "WEBHOOK_SECRET" },
                "job": "relay"
            });
            if let Some(principal) = principal {
                hook["principal"] = serde_json::json!(principal);
            }
            app.webhooks.insert(
                "record".into(),
                serde_json::from_value(hook).expect("fixture webhook"),
            );
            let expected = if principal.is_some() {
                RunsFor::PayloadUser
            } else {
                RunsFor::Nobody
            };
            let exposure = app.derive();
            for job in &exposure.jobs {
                assert_eq!(job.runs_for, vec![expected], "{job:#?}");
                if principal.is_none() {
                    assert_eq!(runs_for_phrase(job), "nobody");
                }
            }
        }
    }

    #[test]
    fn review_try_finally_and_callback_writes_are_followed() {
        let footprint = footprint_of(
            r#"
            import { action } from "albedo";
            function save(row) { append("audit", row); }
            export const go = action(async () => {
                try { await Promise.all([1, 2].map(save)); }
                finally { remove("audit", 1); }
            });
        "#,
            "go",
        );
        assert!(footprint.is_complete(), "{footprint:#?}");
        assert_eq!(footprint.writes.len(), 2, "{footprint:#?}");
    }

    #[test]
    fn review_reexported_helper_is_followed_or_explicitly_unproven() {
        let mut app = App::default();
        app.module(
            "routes/index.tsx",
            r#"
            import { action } from "albedo";
            import { save } from "../barrel";
            export const go = action(() => save());
        "#,
        )
        .module("barrel.ts", "export { save } from './db';")
        .module("db.ts", "export function save() { append('audit', {}); }")
        .import("routes/index.tsx", "../barrel", "barrel.ts")
        .import("barrel.ts", "./db", "db.ts");
        let footprint = app.action("go").footprint;
        assert!(
            footprint
                .writes
                .iter()
                .any(|write| write.collection == "audit")
                || !footprint.is_complete(),
            "{footprint:#?}"
        );
    }

    #[test]
    fn review_deep_helpers_are_bounded_and_named() {
        let mut source =
            String::from("import { action } from 'albedo'; export const go = action(() => h0());");
        for index in 0..128 {
            write!(source, "function h{index}() {{ return h{}(); }}", index + 1).unwrap();
        }
        source.push_str("function h128() { append('audit', {}); }");
        assert!(!footprint_of(&source, "go").is_complete());
    }

    #[test]
    fn review_parallel_derivation_is_byte_stable() {
        let expected = queued_review_app("enqueue('record', {});")
            .derive()
            .to_markdown();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    queued_review_app("enqueue('record', {});")
                        .derive()
                        .to_markdown()
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), expected);
        }
    }

    #[test]
    fn review_drift_accepts_crlf_and_detects_truncated_document() {
        let document = queued_review_app("enqueue('record', {});")
            .derive()
            .to_markdown();
        assert!(drift(&document.replace('\n', "\r\n"), &document).is_empty());
        assert!(!drift(&document[..document.len() / 2], &document).is_empty());
        assert!(Promise::parse(&"x".repeat(65_536)).is_err());
    }

    // ── drift ───────────────────────────────────────────────────────────────

    #[test]
    fn drift_pairs_rows_and_reports_cells() {
        let old = "## Data\n\n| Collection | Who can read | Who can change |\n|---|---|---|\n| `g` | anyone | the author |\n";
        let new = "## Data\n\n| Collection | Who can read | Who can change |\n|---|---|---|\n| `g` | anyone | **anyone** |\n| `h` | nobody | the author |\n";
        assert_eq!(
            drift(old, new),
            vec![
                "~ Data · `g` · Who can change: the author → **anyone**".to_string(),
                "+ Data · `h` · Who can read: nobody · Who can change: the author".to_string(),
            ]
        );
        assert!(
            drift("a\nb\n", "a\nb").is_empty(),
            "trailing newline is not drift"
        );
        assert_eq!(
            drift(
                "## Promises\n\n- **kept** · never: anyone changes g\n",
                "## Promises\n\n- **BROKEN** · never: anyone changes g — `clear` removes from `g`\n",
            ),
            vec![
                "~ Promises · never: anyone changes g · Verdict: kept → BROKEN — `clear` removes \
                 from `g`"
                    .to_string()
            ],
            "a promise changing verdict is one entry, not an addition and a removal"
        );
        assert_eq!(
            drift("## X\n\n- one\n", "## X\n\n- two\n"),
            vec!["+ X · - two", "- X · - one"]
        );
    }
}
