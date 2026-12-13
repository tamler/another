use rusqlite::{params, OptionalExtension, Row};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::store::{Store, Tx};
use crate::time::{fmt_ts, parse_ts};
use crate::{Error, QueuePriority, Result};

const MAX_JOB_ID_CHARS: usize = 64;
const MAX_TEXT_CHARS: usize = 4_000;
const MAX_OUTPUT_LOCATION_CHARS: usize = 512;
const MAX_OWNER_BOT_CHARS: usize = 128;
pub const DEFAULT_JOB_LIMIT: u32 = 100;
pub const MAX_JOB_LIMIT: u32 = 200;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobSubmit {
    pub job_id: String,
    pub goal: String,
    pub inputs: String,
    pub done_criteria: String,
    pub gates: String,
    pub output_location: String,
    pub owner_bot: String,
    pub priority: QueuePriority,
    pub deadline: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobRecord {
    pub job_id: String,
    pub node_id: String,
    pub goal: String,
    pub inputs: String,
    pub done_criteria: String,
    pub gates: String,
    pub output_location: String,
    pub owner_bot: String,
    pub priority: QueuePriority,
    pub deadline: String,
    pub reporter: String,
    pub reported_at: String,
}

impl JobSubmit {
    pub fn validate(&self) -> Result<()> {
        check_job_id(&self.job_id)?;
        check_text("the goal", &self.goal, MAX_TEXT_CHARS, true)?;
        check_text("the inputs", &self.inputs, MAX_TEXT_CHARS, true)?;
        check_text(
            "the done criteria",
            &self.done_criteria,
            MAX_TEXT_CHARS,
            true,
        )?;
        check_text("the gates", &self.gates, MAX_TEXT_CHARS, true)?;
        check_text(
            "the output location",
            &self.output_location,
            MAX_OUTPUT_LOCATION_CHARS,
            false,
        )?;
        check_text("the owner bot", &self.owner_bot, MAX_OWNER_BOT_CHARS, false)?;
        let _ = deadline_ms(&self.deadline)?;
        Ok(())
    }
}

#[derive(Debug)]
struct JobRow {
    job_id: String,
    node_id: String,
    goal: String,
    inputs: String,
    done_criteria: String,
    gates: String,
    output_location: String,
    owner_bot: String,
    priority: QueuePriority,
    deadline_at: i64,
    reporter: String,
    reported_at: i64,
}

impl From<JobRow> for JobRecord {
    fn from(row: JobRow) -> JobRecord {
        JobRecord {
            job_id: row.job_id,
            node_id: row.node_id,
            goal: row.goal,
            inputs: row.inputs,
            done_criteria: row.done_criteria,
            gates: row.gates,
            output_location: row.output_location,
            owner_bot: row.owner_bot,
            priority: row.priority,
            deadline: fmt_ts(row.deadline_at),
            reporter: row.reporter,
            reported_at: fmt_ts(row.reported_at),
        }
    }
}

fn load_row(row: &Row<'_>) -> rusqlite::Result<JobRow> {
    Ok(JobRow {
        job_id: row.get(0)?,
        node_id: row.get(1)?,
        goal: row.get(2)?,
        inputs: row.get(3)?,
        done_criteria: row.get(4)?,
        gates: row.get(5)?,
        output_location: row.get(6)?,
        owner_bot: row.get(7)?,
        priority: QueuePriority::of_rank(row.get(8)?),
        deadline_at: row.get(9)?,
        reporter: row.get(10)?,
        reported_at: row.get(11)?,
    })
}

fn check_job_id(job_id: &str) -> Result<()> {
    let ok = !job_id.is_empty()
        && job_id.chars().count() <= MAX_JOB_ID_CHARS
        && job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "the job id must be 1 to {MAX_JOB_ID_CHARS} characters of letters, digits, '.', '_' or '-'"
        )))
    }
}

fn deadline_ms(deadline: &str) -> Result<i64> {
    parse_ts(deadline).ok_or_else(|| {
        Error::Invalid(
            "the deadline must be an RFC 3339 time with an offset, for example 2026-12-31T23:59:59Z"
                .into(),
        )
    })
}

fn no_unsafe(what: &str, text: &str, multi_line: bool) -> Result<()> {
    let safe = text.chars().all(|c| match c {
        '\n' => multi_line,
        '\t' => multi_line,
        _ => !crate::is_unsafe_text_char(c),
    });
    if safe {
        if !multi_line && text.contains(['\n', '\r', '\t']) {
            return Err(Error::Invalid(format!(
                "{what} must be one line of text: no line breaks, tabs, escape or other control characters"
            )));
        }
        if multi_line && text.contains('\r') {
            return Err(Error::Invalid(format!(
                "{what} contains a carriage return: end lines with a line feed only (convert CRLF line endings first)"
            )));
        }
        return Ok(());
    }
    Err(Error::Invalid(if multi_line {
        format!(
            "{what} must be plain text: line breaks and tabs are allowed, escape and other control characters are not"
        )
    } else {
        format!(
            "{what} must be one line of text: no line breaks, tabs, escape or other control characters"
        )
    }))
}

fn check_text(what: &str, text: &str, max: usize, multi_line: bool) -> Result<()> {
    if text.trim().is_empty() {
        return Err(Error::Invalid(format!("{what} must not be empty")));
    }
    no_unsafe(what, text, multi_line)?;
    if text.chars().count() > max {
        return Err(Error::Invalid(format!("{what} is longer than {max} characters")));
    }
    Ok(())
}

fn current_reporter(tx: &Tx<'_>) -> Result<crate::identity::AgentRef> {
    match tx.caller {
        crate::store::Caller::Actor(proof) => crate::actor_leases::acting_agent(tx, tx.now, tx.node_id, proof),
        crate::store::Caller::Guarded => Err(Error::Forbidden(
            "NO_ACTOR: names and --agent are not authority. Use the private another.agent/1 channel. An operator may explicitly leave guarded participation with --unguarded-repair for legacy records"
                .into(),
        )),
        crate::store::Caller::Repair => Err(Error::Forbidden(
            "NO_ACTOR: job submit requires an authenticated actor".into(),
        )),
    }
}

fn load_job(conn: &rusqlite::Connection, job_id: &str) -> Result<Option<JobRecord>> {
    Ok(conn
        .query_row(
            "SELECT job_id, node_id, goal, inputs, done_criteria, gates, output_location, owner_bot, priority, deadline_at, reporter, reported_at FROM jobs WHERE job_id = ?1",
            [job_id],
            |row| Ok(JobRecord::from(load_row(row)?)),
        )
        .optional()?)
}

fn same_submission(existing: &JobRecord, input: &JobSubmit, reporter: &str, deadline_at: i64) -> bool {
    existing.goal == input.goal
        && existing.inputs == input.inputs
        && existing.done_criteria == input.done_criteria
        && existing.gates == input.gates
        && existing.output_location == input.output_location
        && existing.owner_bot == input.owner_bot
        && existing.priority == input.priority
        && existing.deadline == fmt_ts(deadline_at)
        && existing.reporter == reporter
}

impl Store {
    pub fn job_submit(&self, input: JobSubmit) -> Result<JobRecord> {
        input.validate()?;
        let deadline_at = deadline_ms(&input.deadline)?;
        self.write(|tx| {
            let reporter = current_reporter(tx)?;
            if let Some(existing) = load_job(tx, &input.job_id)? {
                if existing.reporter != reporter.address {
                    return Err(Error::Forbidden(format!(
                        "job {} was already submitted by {}; only that reporter may resubmit it",
                        input.job_id, existing.reporter
                    )));
                }
                if same_submission(&existing, &input, &reporter.address, deadline_at) {
                    return Ok(existing);
                }
                return Err(Error::Conflict(format!(
                    "job {} already exists with different content; identical resubmission is allowed, edits are not",
                    input.job_id
                )));
            }
            let payload = json!({
                "job_id": input.job_id,
                "goal": input.goal,
                "inputs": input.inputs,
                "done_criteria": input.done_criteria,
                "gates": input.gates,
                "output_location": input.output_location,
                "owner_bot": input.owner_bot,
                "priority": input.priority.as_str(),
                "deadline": fmt_ts(deadline_at),
                "reporter": reporter.address,
            });
            let event_id = tx.emit(&reporter.id, "job.submitted", payload)?;
            tx.execute(
                "INSERT INTO jobs (job_id, node_id, goal, inputs, done_criteria, gates, output_location, owner_bot, priority, deadline_at, reporter, reported_at, event_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    input.job_id,
                    tx.node_id,
                    input.goal,
                    input.inputs,
                    input.done_criteria,
                    input.gates,
                    input.output_location,
                    input.owner_bot,
                    input.priority.rank(),
                    deadline_at,
                    reporter.address,
                    tx.now,
                    event_id,
                ],
            )?;
            self.job_show_tx(tx, &input.job_id)
        })
    }

    pub fn job_show(&self, job_id: &str) -> Result<JobRecord> {
        self.read(|conn| {
            load_job(conn, job_id)?.ok_or_else(|| Error::NotFound(format!("job {job_id}")))
        })
    }

    pub fn jobs(&self, limit: u32) -> Result<Vec<JobRecord>> {
        let limit = if limit == 0 { DEFAULT_JOB_LIMIT } else { limit.min(MAX_JOB_LIMIT) };
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT job_id, node_id, goal, inputs, done_criteria, gates, output_location, owner_bot, priority, deadline_at, reporter, reported_at
                 FROM jobs ORDER BY reported_at DESC, job_id LIMIT ?1",
            )?;
            stmt.query_map([i64::from(limit)], |row| Ok(JobRecord::from(load_row(row)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    fn job_show_tx(&self, tx: &Tx<'_>, job_id: &str) -> Result<JobRecord> {
        load_job(tx, job_id)?.ok_or_else(|| Error::NotFound(format!("job {job_id}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_contract::{AgentEnvelope, AgentOperation, CompatibilityAction};
    use crate::store::Clock;

    fn setup() -> (Store, crate::RegisteredActor, crate::RegisteredActor) {
        let store = Store::open_in_memory(Clock::System).unwrap();
        let participant = store.enroll_participant().unwrap();
        let reporter = store
            .register_actor(&participant, "reporter", "reporter", None)
            .unwrap();
        let other = store
            .register_actor(&participant, "other", "other", None)
            .unwrap();
        (store, reporter, other)
    }

    fn sample(job_id: &str) -> JobSubmit {
        JobSubmit {
            job_id: job_id.into(),
            goal: "Ship the docs update".into(),
            inputs: "README.md\ndocs/JOBS.md".into(),
            done_criteria: "PR open with docs and tests".into(),
            gates: "fmt\nclippy\ncopy lint".into(),
            output_location: "/tmp/receipts/job-17".into(),
            owner_bot: "codex-reviewer".into(),
            priority: QueuePriority::High,
            deadline: "2026-12-31T23:59:59Z".into(),
        }
    }

    #[test]
    fn submit_round_trips_without_claims_or_leases() {
        let (store, reporter, _) = setup();
        let record = store
            .with_actor(&reporter.proof)
            .job_submit(sample("job-17"))
            .unwrap();
        assert_eq!(record.job_id, "job-17");
        assert_eq!(record.reporter, reporter.actor.name);
        assert_eq!(record.priority, QueuePriority::High);
        assert_eq!(record.deadline, "2026-12-31T23:59:59.000Z");
        assert_eq!(store.job_show("job-17").unwrap().goal, record.goal);
        assert_eq!(store.jobs(10).unwrap()[0].job_id, "job-17");
        let counts: (i64, i64, i64, i64) = store
            .read(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT count(*) FROM jobs WHERE job_id = 'job-17'",
                        [],
                        |row| row.get(0),
                    )?,
                    conn.query_row(
                        "SELECT count(*) FROM queue_items WHERE state = 'claimed'",
                        [],
                        |row| row.get(0),
                    )?,
                    conn.query_row(
                        "SELECT count(*) FROM right_leases WHERE released_at IS NULL",
                        [],
                        |row| row.get(0),
                    )?,
                    conn.query_row(
                        "SELECT count(*) FROM transport_sessions",
                        [],
                        |row| row.get(0),
                    )?,
                ))
            })
            .unwrap();
        assert_eq!(counts, (1, 0, 0, 0));
    }

    #[test]
    fn identical_resubmission_is_idempotent_but_edits_and_takeovers_are_refused() {
        let (store, reporter, other) = setup();
        let scoped = store.with_actor(&reporter.proof);
        let first = scoped.job_submit(sample("job-18")).unwrap();
        let again = scoped.job_submit(sample("job-18")).unwrap();
        assert_eq!(first.job_id, again.job_id);
        let mut changed = sample("job-18");
        changed.goal = "Changed".into();
        match scoped.job_submit(changed) {
            Err(Error::Conflict(message)) => {
                assert!(message.contains("identical resubmission"), "{message}")
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        match store.with_actor(&other.proof).job_submit(sample("job-18")) {
            Err(Error::Forbidden(message)) => {
                assert!(message.contains("only that reporter"), "{message}")
            }
            other => panic!("expected forbidden, got {other:?}"),
        }
    }

    #[test]
    fn invalid_fields_and_no_actor_are_refused() {
        let (store, reporter, _) = setup();
        let mut invalid = sample("bad id with spaces");
        match store.with_actor(&reporter.proof).job_submit(invalid.clone()) {
            Err(Error::Invalid(message)) => assert!(message.contains("job id"), "{message}"),
            other => panic!("expected invalid id, got {other:?}"),
        }
        invalid = sample("job-19");
        invalid.deadline = "not-a-time".into();
        match store.with_actor(&reporter.proof).job_submit(invalid) {
            Err(Error::Invalid(message)) => assert!(message.contains("deadline"), "{message}"),
            other => panic!("expected invalid deadline, got {other:?}"),
        }
        match store.job_submit(sample("job-20")) {
            Err(Error::Forbidden(message)) => assert!(message.starts_with("NO_ACTOR"), "{message}"),
            other => panic!("expected NO_ACTOR, got {other:?}"),
        }
    }

    #[test]
    fn compatibility_path_submits_the_same_record() {
        let (store, reporter, _) = setup();
        let response = store
            .agent_contract(AgentEnvelope {
                major: 1,
                minor: 0,
                request_id: "job-submit".into(),
                required_features: Vec::new(),
                operation: AgentOperation::Compatibility {
                    actor: reporter.proof.clone(),
                    action: CompatibilityAction::JobSubmit(sample("job-21")),
                },
            })
            .unwrap();
        assert_eq!(response["result"]["projection"]["job_id"], "job-21");
        assert_eq!(response["result"]["leases"], json!([]));
    }
}
