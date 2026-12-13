//! `another job`: record and read job briefs. Job records are information only.

use std::process::ExitCode;

use another_core::{JobSubmit, QueuePriority, Store, DEFAULT_JOB_LIMIT};
use clap::{Args, Subcommand, ValueEnum};

use crate::cli::emit;
use crate::output;

pub(crate) fn requires_actor(cmd: &JobCmd) -> bool {
    matches!(cmd, JobCmd::Submit { .. })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum JobPriorityArg {
    High,
    Normal,
}

impl From<JobPriorityArg> for QueuePriority {
    fn from(priority: JobPriorityArg) -> QueuePriority {
        match priority {
            JobPriorityArg::High => QueuePriority::High,
            JobPriorityArg::Normal => QueuePriority::Normal,
        }
    }
}

#[derive(Debug, Args)]
pub struct JobSubmitArgs {
    /// Stable job id, for example doc-brief-17.
    #[arg(long)]
    pub job_id: String,
    /// What the job is for.
    #[arg(long)]
    pub goal: String,
    /// Inputs or references the reporter says the job needs.
    #[arg(long)]
    pub inputs: String,
    /// What must be true for the job to count as done.
    #[arg(long)]
    pub done_criteria: String,
    /// Gates or checks the reporter says apply.
    #[arg(long)]
    pub gates: String,
    /// Where the reporter expects outputs to be left.
    #[arg(long)]
    pub output_location: String,
    /// The bot or actor that owns the job on the reporter's side.
    #[arg(long)]
    pub owner_bot: String,
    /// Information only. Another does not schedule or dispatch from it.
    #[arg(long, value_enum)]
    pub priority: JobPriorityArg,
    /// RFC 3339 time with an offset.
    #[arg(long)]
    pub deadline: String,
}

#[derive(Debug, Subcommand)]
pub enum JobCmd {
    /// Record a job brief as information only. Requires an authenticated actor.
    Submit {
        #[command(flatten)]
        input: JobSubmitArgs,
    },
    /// Show one recorded job brief.
    Show {
        job_id: String,
    },
    /// List recorded job briefs, newest first.
    List {
        #[arg(long, default_value_t = DEFAULT_JOB_LIMIT)]
        limit: u32,
    },
}

fn core_submit(input: JobSubmitArgs) -> JobSubmit {
    JobSubmit {
        job_id: input.job_id,
        goal: input.goal,
        inputs: input.inputs,
        done_criteria: input.done_criteria,
        gates: input.gates,
        output_location: input.output_location,
        owner_bot: input.owner_bot,
        priority: input.priority.into(),
        deadline: input.deadline,
    }
}

pub fn run(store: &Store, cmd: JobCmd, json: bool) -> anyhow::Result<ExitCode> {
    let code = match cmd {
        JobCmd::Submit { input } => {
            let input = core_submit(input);
            input.validate()?;
            let item = store.job_submit(input)?;
            emit(json, &item, output::job_record)
        }
        JobCmd::Show { job_id } => {
            let item = store.job_show(&job_id)?;
            emit(json, &item, output::job_record)
        }
        JobCmd::List { limit } => {
            let items = store.jobs(limit)?;
            emit(json, &items, |items| output::job_records(items))
        }
    };
    Ok(code)
}
