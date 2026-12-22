//! What the alate has told itself to do, and when.
//!
//! A crontab entry is a name, a five-field schedule and a prompt. When an entry
//! comes due the daemon opens a **session of its own** for it and runs the
//! prompt there, so a job never reads or disturbs the conversation somebody is
//! having. That is the whole reason this replaced the older `wake` tool, which
//! could only nudge one shared appointment.
//!
//! The file is `cron.json` in the home. The `cron` tool writes it and a person
//! can edit it; there is one of it, so there is never a question of which
//! crontab won.
//!
//! Something that happens **once** is a follow-up, and is not in this file. It
//! is an event in the [`store`](crate::store) that has a time, and it comes
//! back to the session that made it. The same tool writes both, and here is
//! what the tool does.
//!
//! Times are **local**. `0 9 * * *` is nine in the morning where the machine
//! is, which is what cron has always meant.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aphid_agent::rt::{Component, Composition, Context};
use aphid_agent::{ToolHandler, ToolOutcome, Toolbox, tool_fn};
use chrono::{DateTime, Local, Months, NaiveDateTime, Utc};
use croner::Cron;
use croner::parser::{CronParser, Seconds};
use serde::{Deserialize, Serialize};

use crate::gateway::{Inbox, Origin};
use crate::sessions::Kind;
use crate::store::{
    Accepted, Body, EventKey, FollowUp, JobName, NewEvent, SessionId, Source, Target,
};

/// The format version written by this build.
pub const VERSION: u32 = 1;

/// The most entries one alate may hold.
///
/// A bound so a model in a loop cannot fill the disk, and high enough that
/// nobody legitimate will meet it.
pub const MAX_ENTRIES: usize = 64;

/// One scheduled job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    /// A five-field cron expression: minute, hour, day of month, month, day of
    /// week.
    pub schedule: String,
    pub prompt: String,
    /// When this last ran. Absent until it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<DateTime<Local>>,
    /// When this job was written. A job that has never run counts its first
    /// occurrence from here, so writing one at eight in the evening does not
    /// make it run for the nine o'clock that is already past.
    ///
    /// An entry from an older file, or one somebody wrote by hand, has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Local>>,
    /// The conversation this job was scheduled in, and may write back to.
    ///
    /// A job runs where nobody is watching, so without this there is nowhere
    /// for it to report to. Absent for a job scheduled somewhere that is not a
    /// conversation anybody returns to, and for one written by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

/// The whole file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct File {
    version: u32,
    entries: Vec<Entry>,
}

impl Default for File {
    fn default() -> Self {
        Self {
            version: VERSION,
            entries: Vec::new(),
        }
    }
}

/// The jobs, and when each is next due.
pub struct Crontab {
    path: PathBuf,
    entries: Vec<Entry>,
    /// When this was opened. An entry that has never run measures from here, so
    /// a daemon that has just started does not fire every job it has.
    opened: DateTime<Local>,
}

impl Crontab {
    /// Read the crontab. A missing file is an empty one.
    ///
    /// Returns what could not be read as well. A crontab somebody edited by
    /// hand into nonsense must not stop the alate from starting, but it must
    /// not be silently ignored either: the diagnostics reach the gateway as
    /// notices.
    #[must_use]
    pub fn open(path: &Path) -> (Self, Vec<String>) {
        Self::open_at(path, Local::now())
    }

    /// Read the crontab as of a moment.
    ///
    /// [`open`](Self::open) reads the clock. This takes one, so a caller can
    /// say when the watch started: a test plays a daemon that has been up for
    /// hours without waiting for them.
    #[must_use]
    pub fn open_at(path: &Path, opened: DateTime<Local>) -> (Self, Vec<String>) {
        let mut problems = Vec::new();
        let entries = match std::fs::read_to_string(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                problems.push(format!("{}: {error}", path.display()));
                Vec::new()
            }
            Ok(text) if text.trim().is_empty() => Vec::new(),
            Ok(text) => match serde_json::from_str::<File>(&text) {
                Ok(file) if file.version > VERSION => {
                    problems.push(format!(
                        "{}: version {} was written by a newer aphid; this one understands \
                         {VERSION}",
                        path.display(),
                        file.version
                    ));
                    Vec::new()
                }
                Ok(file) => file.entries,
                Err(error) => {
                    problems.push(format!("{}: {error}", path.display()));
                    Vec::new()
                }
            },
        };

        // An entry whose schedule no longer parses is dropped, and said out
        // loud. Keeping it would mean checking it against the clock for ever
        // and failing every time.
        let mut kept = Vec::new();
        for entry in entries {
            match parse(&entry.schedule) {
                Ok(_) => kept.push(entry),
                Err(reason) => problems.push(format!(
                    "cron {}: {reason}; the entry was dropped",
                    entry.name
                )),
            }
        }

        (
            Self {
                path: path.to_path_buf(),
                entries: kept,
                opened,
            },
            problems,
        )
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    #[must_use]
    pub fn find(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    /// Add a job, replacing any of the same name.
    ///
    /// # Errors
    ///
    /// Fails when the name, the schedule or the prompt is not one a crontab may
    /// hold.
    pub fn set(
        &mut self,
        name: &str,
        schedule: &str,
        prompt: &str,
        origin: Option<&Origin>,
    ) -> Result<Entry, String> {
        let name = name.trim();
        crate::home::check_name(name).map_err(|error| error.to_string())?;

        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err("a job needs a prompt to run".to_owned());
        }
        parse(schedule)?;

        if self.find(name).is_none() && self.entries.len() >= MAX_ENTRIES {
            return Err(format!("an alate cannot hold more than {MAX_ENTRIES} jobs"));
        }

        let entry = Entry {
            name: name.to_owned(),
            schedule: schedule.trim().to_owned(),
            prompt: prompt.to_owned(),
            // A rewritten job starts again: its old `last` belongs to a
            // schedule that no longer exists.
            last: None,
            since: Some(Local::now()),
            // A rewrite answers wherever it was rewritten, which is the
            // conversation whose person is asking for it now.
            origin: origin.cloned(),
        };
        self.entries.retain(|held| held.name != name);
        self.entries.push(entry.clone());
        self.entries
            .sort_by(|left, right| left.name.cmp(&right.name));
        self.save();
        Ok(entry)
    }

    /// Drop a job. `true` when there was one.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.name != name.trim());
        let removed = self.entries.len() != before;
        if removed {
            self.save();
        }
        removed
    }

    /// When a job next runs.
    #[must_use]
    pub fn next_for(&self, entry: &Entry, after: DateTime<Local>) -> Option<DateTime<Local>> {
        parse(&entry.schedule)
            .ok()?
            .find_next_occurrence(&after, false)
            .ok()
    }

    /// The jobs whose time has come, each with the first occurrence that went
    /// past.
    ///
    /// Nothing is marked, so asking again gives the same answer. That is what
    /// lets the daemon store a job before it says the job has run: a crash in
    /// between finds the same occurrence, and not a new one.
    #[must_use]
    pub fn missed(&self, now: DateTime<Local>) -> Vec<(Entry, DateTime<Local>)> {
        self.entries
            .iter()
            .filter_map(|entry| {
                // The later of the two: a job written after the daemon came up
                // counts from the writing, and a job the daemon found on disk
                // counts from the open. Either one alone is wrong — `opened`
                // makes a new job fire for an occurrence that went past before
                // it existed, and `since` makes a restart skip the occurrence a
                // job written yesterday is waiting for.
                let after = entry.last.unwrap_or_else(|| {
                    entry
                        .since
                        .map_or(self.opened, |since| since.max(self.opened))
                });
                let next = parse(&entry.schedule)
                    .ok()?
                    .find_next_occurrence(&after, false)
                    .ok()?;
                (next <= now).then(|| (entry.clone(), next))
            })
            .collect()
    }

    /// The jobs due now, marked as run.
    ///
    /// A job that was missed while the alate was stopped runs **once** when it
    /// comes back, not once for every occurrence that passed: `last` moves to
    /// now, not to the moment that was missed. A daily job and a week of
    /// downtime is one run, which is what anybody wants and what a naive
    /// catch-up gets wrong.
    pub fn due(&mut self, now: DateTime<Local>) -> Vec<Entry> {
        let missed = self.missed(now);
        for (due, _) in &missed {
            if let Some(entry) = self.entries.iter_mut().find(|held| held.name == due.name) {
                entry.last = Some(now);
            }
        }
        if !missed.is_empty() {
            self.save();
        }
        missed
            .into_iter()
            .map(|(entry, _)| Entry {
                last: Some(now),
                ..entry
            })
            .collect()
    }

    /// The jobs, for the system prompt.
    ///
    /// The schedule and what it means in words, so the model can check its own
    /// arithmetic, and the prompt, so it knows what it already asked itself to
    /// do and does not schedule it twice.
    #[must_use]
    pub fn prompt_section(&self) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let mut text = String::from(
            "\n\n<scheduled_jobs>\nJobs you have scheduled. Each runs in a session of its own, \
             which will not remember this conversation. Use `cron` to add one, change one, or \
             remove one.\n",
        );
        text.push_str(&self.lines());
        text.push_str("</scheduled_jobs>");
        Some(text)
    }

    /// The jobs, a line for each.
    fn lines(&self) -> String {
        let mut text = String::new();
        for entry in &self.entries {
            let meaning = parse(&entry.schedule)
                .map(|cron| cron.describe())
                .unwrap_or_default();
            // Where it answers, so the model knows the capability exists while
            // it is still writing the job rather than only once the job runs.
            let answers = entry
                .origin
                .as_ref()
                .map(|origin| format!(" — answers in {}", origin.label))
                .unwrap_or_default();
            text.push_str(&format!(
                "{} — {} ({}) — {}{}\n",
                entry.name,
                entry.schedule,
                meaning.trim().trim_end_matches('.'),
                entry.prompt,
                answers
            ));
        }
        text
    }

    /// Write the crontab back.
    ///
    /// Through a temporary sibling and a rename, so a daemon killed mid-write
    /// cannot leave a crontab that then fails to load.
    fn save(&self) {
        let file = File {
            version: VERSION,
            entries: self.entries.clone(),
        };
        if let Ok(text) = serde_json::to_string_pretty(&file) {
            let _ = aphid_core::catalog::write_atomically(&self.path, &format!("{text}\n"));
        }
    }
}

/// Read a schedule, in the one dialect this accepts.
///
/// Seconds are refused on purpose. croner takes them optionally, which would
/// make `0 0 9 * * *` parse as "at nine, on the second" rather than as the
/// six-field pattern somebody meant — a job an hour early every day, and no
/// error to explain it. Five fields, or a message saying so.
///
/// # Errors
///
/// Fails with the sentence to show whoever wrote the schedule.
pub fn parse(schedule: &str) -> Result<Cron, String> {
    let schedule = schedule.trim();
    if schedule.is_empty() {
        return Err("a job needs a schedule, such as `0 9 * * *`".to_owned());
    }
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .build()
        .parse(schedule)
        .map_err(|error| {
            format!(
                "{schedule:?} is not a schedule: {error}. Use five fields — minute, hour, day of \
                 month, month, day of week — as in `0 9 * * *` or `*/15 * * * MON-FRI`"
            )
        })
}

/// A crontab shared by the daemon loop and the `cron` tool.
pub type Shared = Arc<Mutex<Crontab>>;

/// Take the lock, and take it even when another thread panicked holding it.
///
/// The file on disk is whole either way, and refusing every later job would
/// turn one failed tool call into an alate that never wakes again.
pub(crate) fn lock(crontab: &Shared) -> std::sync::MutexGuard<'_, Crontab> {
    match crontab.lock() {
        Ok(crontab) => crontab,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// How a moment is written: in local time, as the clock on the wall has it.
const MOMENTS: [&str; 4] = [
    "%Y-%m-%d %H:%M",
    "%Y-%m-%dT%H:%M",
    "%Y-%m-%d %H:%M:%S",
    "%Y-%m-%dT%H:%M:%S",
];

/// How a moment is said back.
const SAID: &str = "%Y-%m-%d %H:%M %Z";

/// Read when a follow-up is due: `2026-12-24 09:00`, or `+2h` from now.
///
/// # Errors
///
/// Fails with the sentence to show whoever wrote it, also when the moment is
/// past or more than a year ahead: both are a date somebody got wrong.
pub fn moment(at: &str, now: DateTime<Local>) -> Result<DateTime<Local>, String> {
    let far = || format!("{at:?} is more than a year ahead; `at` is for something nearer");
    let when = match at.strip_prefix('+') {
        Some(wait) => {
            let wait = crate::config::duration(wait)
                .map_err(|why| format!("{at:?} is not a wait: {why}, as in `+2h`"))?
                .unwrap_or_default();
            chrono::Duration::from_std(wait)
                .ok()
                .and_then(|wait| now.checked_add_signed(wait))
                .ok_or_else(far)?
        }
        None => MOMENTS
            .iter()
            .find_map(|format| NaiveDateTime::parse_from_str(at, format).ok())
            .ok_or_else(|| {
                format!(
                    "{at:?} is not a time: use a local date and time, as in `2026-12-24 09:00`, \
                     or a wait, as in `+2h`"
                )
            })?
            .and_local_timezone(Local)
            // An hour that comes twice, when the clocks go back, is the first.
            .earliest()
            .ok_or_else(|| {
                format!("there is no {at:?} here: the clocks go forward over that hour")
            })?,
    };
    if when <= now {
        return Err(format!(
            "{at:?} is not ahead of now, which is {}",
            now.format(SAID)
        ));
    }
    if when.with_timezone(&Utc) > now.with_timezone(&Utc) + Months::new(12) {
        return Err(far());
    }
    Ok(when)
}

/// The follow-ups that wait, for the system prompt: what
/// [`Crontab::prompt_section`] is for the jobs.
#[must_use]
pub fn follow_up_section(waiting: &[FollowUp]) -> Option<String> {
    if waiting.is_empty() {
        return None;
    }
    Some(format!(
        "\n\n<follow_ups>\nWhat you have told yourself to come back to, once each. Each runs in \
         the session that scheduled it. Use `cron` to add one, change one, or remove \
         one.\n{}</follow_ups>",
        follow_up_lines(waiting)
    ))
}

fn follow_up_lines(waiting: &[FollowUp]) -> String {
    waiting
        .iter()
        .map(|follow_up| {
            let from = follow_up
                .origin
                .as_ref()
                .map(|origin| format!(" — from {}", origin.label))
                .unwrap_or_default();
            format!(
                "{} — once at {} — {}{from}\n",
                follow_up.name.as_str(),
                follow_up.at.with_timezone(&Local).format(SAID),
                follow_up.prompt,
            )
        })
        .collect()
}

#[derive(Debug, Default, Deserialize)]
pub struct CronParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
}

/// The session a `cron` tool is called in.
///
/// It comes from the session and not from the arguments: the model does not
/// know which conversation it is in, and asking it to name one would be asking
/// it to guess.
#[derive(Clone, Debug)]
pub struct Caller {
    session: SessionId,
    /// Where a follow-up made here comes back to.
    target: Target,
    /// The conversation written onto a job, for the job to answer in.
    origin: Option<Origin>,
}

impl Caller {
    #[must_use]
    pub fn new(session: SessionId, kind: &Kind) -> Self {
        Self {
            target: match kind {
                Kind::Resident => Target::Resident,
                Kind::Attached { .. } | Kind::Cron { .. } => Target::Session(session.clone()),
            },
            origin: kind.origin(session.as_str()),
            session,
        }
    }
}

/// `cron` — schedule a prompt, change one, remove one, or list them.
#[must_use]
pub fn cron_tool(crontab: Shared, inbox: Inbox, caller: Caller) -> impl ToolHandler {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "What to call it. Scheduling under a name that exists replaces \
                                it. Leave everything out to list what is scheduled."
            },
            "schedule": {
                "type": "string",
                "description": "For something that happens again and again. Five fields — minute, \
                                hour, day of month, month, day of week — in local time, as in \
                                `0 9 * * *`. Use `off` to remove a job or a follow-up."
            },
            "at": {
                "type": "string",
                "description": "For something that happens once, in place of `schedule`. A local \
                                date and time, as in `2026-12-24 09:00`, or a wait, as in `+2h`. \
                                At most a year ahead."
            },
            "prompt": {
                "type": "string",
                "description": "What to do when it runs. Write it for someone who will not \
                                remember this conversation."
            }
        },
        "additionalProperties": false
    });
    let mut description = "Schedule a prompt to run later. With `schedule` it is a job, which \
                           runs again and again, in a session of its own that starts empty and \
                           will not remember what you are doing now — so put everything it needs \
                           in the prompt. Your memory is shared with it, so a job can write facts \
                           you will recall afterwards. With `at` it is a follow-up, which runs \
                           once and comes back to this session. If this session has closed by \
                           then, it runs in a new one, like a job. Give `schedule` or `at`, and \
                           not both."
        .to_owned();
    if let Some(origin) = &caller.origin {
        description.push_str(&format!(
            " A job scheduled here can write back into this conversation ({}) with \
             `send_message`, so tell it in the prompt what is worth reporting.",
            origin.label
        ));
    }

    tool_fn(
        "cron",
        description,
        schema,
        move |params: CronParams, _cx| {
            let crontab = crontab.clone();
            let inbox = inbox.clone();
            let caller = caller.clone();
            async move {
                match change(&mut lock(&crontab), &inbox, &caller, &params, Local::now()) {
                    Ok(said) => ToolOutcome::text(said),
                    Err(why) => ToolOutcome::error(why),
                }
            }
        },
    )
}

/// Do what one call of `cron` asks, and say what became of it.
///
/// The crontab is locked for all of it, which is what keeps one name from
/// becoming a job and a follow-up at the same time.
fn change(
    crontab: &mut Crontab,
    inbox: &Inbox,
    caller: &Caller,
    params: &CronParams,
    now: DateTime<Local>,
) -> Result<String, String> {
    fn given(said: Option<&String>) -> Option<&str> {
        said.map(|said| said.trim()).filter(|said| !said.is_empty())
    }
    // `off` removes, the way `heartbeat.every` turns the heartbeat off. One
    // spelling for "not any more", across the whole configuration.
    let off = |said: &str| matches!(said, "off" | "never" | "none");

    let waiting = inbox
        .store()
        .follow_ups()
        .map_err(|error| error.to_string())?;
    let (schedule, at) = (given(params.schedule.as_ref()), given(params.at.as_ref()));
    let prompt = given(params.prompt.as_ref()).unwrap_or_default();
    let Some(name) = given(params.name.as_ref()) else {
        if schedule.is_some() || at.is_some() || !prompt.is_empty() {
            return Err("a job or a follow-up needs a name".to_owned());
        }
        let lines = crontab.lines() + follow_up_lines(&waiting).as_str();
        return Ok(if lines.is_empty() {
            "nothing is scheduled".to_owned()
        } else {
            lines
        });
    };
    let held = waiting
        .iter()
        .find(|follow_up| follow_up.name.as_str() == name);

    match (schedule, at) {
        (Some(_), Some(_)) => Err(
            "give `schedule` for something that happens again and again, or `at` for something \
             that happens once, and not both"
                .to_owned(),
        ),
        (None, None) => Err(format!(
            "{name} needs a `schedule` or an `at` to be scheduled, or `off` as its schedule to be \
             removed"
        )),
        (Some(word), None) | (None, Some(word)) if off(word) => {
            let forgotten = inbox
                .forget(&JobName::new(name))
                .map_err(|error| error.to_string())?;
            if crontab.remove(name) || forgotten {
                Ok(format!("{name} will not run again"))
            } else {
                Err(format!("there is no job and no follow-up called {name}"))
            }
        }
        (Some(schedule), None) => {
            if held.is_some() {
                return Err(taken(name, "a follow-up"));
            }
            let entry = crontab.set(name, schedule, prompt, caller.origin.as_ref())?;
            // The next run, said back, so the model's reading of its own
            // expression is checked against what will actually happen.
            Ok(match crontab.next_for(&entry, now) {
                Some(next) => format!(
                    "{} is scheduled: {}. It runs next at {}",
                    entry.name,
                    entry.schedule,
                    next.format(SAID)
                ),
                None => format!(
                    "{} is scheduled: {}. Nothing matches it in the next hundred years, so it \
                     may never run",
                    entry.name, entry.schedule
                ),
            })
        }
        (None, Some(at)) => {
            if crontab.find(name).is_some() {
                return Err(taken(name, "a job"));
            }
            crate::home::check_name(name).map_err(|error| error.to_string())?;
            if prompt.is_empty() {
                return Err("a follow-up needs a prompt to run".to_owned());
            }
            if held.is_none() && waiting.len() >= MAX_ENTRIES {
                return Err(format!(
                    "an alate cannot hold more than {MAX_ENTRIES} follow-ups"
                ));
            }
            let when = moment(at, now)?;
            follow_up(inbox, caller, name, prompt, when, now)?;
            let instead = held
                .map(|held| {
                    format!(
                        ", in place of the one that was due at {}",
                        held.at.with_timezone(&Local).format(SAID)
                    )
                })
                .unwrap_or_default();
            Ok(format!(
                "{name} runs once, in this session, at {}{instead}",
                when.format(SAID)
            ))
        }
    }
}

fn taken(name: &str, what: &str) -> String {
    format!("{name} is the name of {what} already. Remove that one first, or use another name")
}

/// Put a follow-up in the inbox, for the session it was made in.
fn follow_up(
    inbox: &Inbox,
    caller: &Caller,
    name: &str,
    prompt: &str,
    when: DateTime<Local>,
    now: DateTime<Local>,
) -> Result<(), String> {
    let name = JobName::new(name);
    let accepted = inbox
        .accept(&NewEvent {
            key: EventKey::follow_up(&caller.session, &name, now.with_timezone(&Utc)),
            source: Source::FollowUp {
                name,
                origin: caller.origin.clone(),
            },
            target: caller.target.clone(),
            body: Body::Text(prompt.to_owned()),
            not_before: when.with_timezone(&Utc),
        })
        .map_err(|error| error.to_string())?;
    match accepted {
        Accepted::Stored | Accepted::Duplicate => Ok(()),
        // Its terminal went while it was still saying this.
        Accepted::NoSession | Accepted::Skipped => {
            Err("this session is closed, so nothing was scheduled".to_owned())
        }
    }
}

/// Ships the `cron` tool of one session, and nothing else.
///
/// It subscribes to no hooks: the crontab is read by the daemon loop, not by
/// anything inside a run.
///
/// One for each session, scoped to it, because the tool speaks for that
/// session: a job scheduled through it answers there, and a follow-up comes
/// back there.
pub struct CronComponent {
    crontab: Shared,
    inbox: Inbox,
    caller: Caller,
    tools: Arc<Toolbox>,
}

impl CronComponent {
    #[must_use]
    pub fn new(crontab: Shared, inbox: Inbox, caller: Caller, composition: &Composition) -> Self {
        Self {
            crontab,
            inbox,
            caller,
            tools: Arc::clone(&composition.tools),
        }
    }
}

impl Component for CronComponent {
    fn name(&self) -> &str {
        "cron"
    }

    fn apply(&self, ctx: &Context) -> Result<(), String> {
        let tool = cron_tool(
            self.crontab.clone(),
            self.inbox.clone(),
            self.caller.clone(),
        );
        let session = self.caller.session.as_str().to_owned();
        self.tools.contribute_scoped(ctx, session, Arc::new(tool));
        Ok(())
    }
}
