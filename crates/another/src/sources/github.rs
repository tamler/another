//! Read-only GitHub pull request polling through the user's existing `gh` login.
use std::io::Write;
use std::process::{Command, Stdio};

use super::Observation;
use another_core::alerts::ExternalFact;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const PAGE_SIZE: u32 = 50;
const MAX_PAGES: usize = 20;
const MIN_POLL_MS: i64 = 60_000;
const QUERY: &str = r#"query($owner:String!, $name:String!, $after:String, $first:Int!) {
  repository(owner:$owner, name:$name) {
    pullRequests(first:$first, after:$after, states:[OPEN, CLOSED, MERGED], orderBy:{field:UPDATED_AT,direction:DESC}) {
      nodes { number state mergedAt headRefOid commits(last:1) { nodes { commit { oid statusCheckRollup { state } } } } }
      pageInfo { hasNextPage endCursor }
    }
  }
}"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct State {
    pub after: Option<String>,
    pub backoff_until: i64,
    pub last_poll_at: i64,
    pub failures: u32,
    pub initialized: bool,
    pub checks: std::collections::BTreeMap<String, (String, String)>,
    pub merged: std::collections::BTreeMap<String, String>,
}

fn command_page(repo: &str, after: Option<&str>) -> Result<Value, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| "repository must be OWNER/REPO".to_owned())?;
    let input = serde_json::json!({
        "query": QUERY,
        "variables": {"owner": owner, "name": name, "after": after, "first": PAGE_SIZE}
    });
    let mut child = Command::new("gh")
        .args(["api", "graphql", "--hostname", "github.com", "--input", "-"])
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "gh is unavailable".to_owned())?;
    let sent = child
        .stdin
        .take()
        .ok_or_else(|| "gh stdin unavailable".to_owned())?
        .write_all(input.to_string().as_bytes());
    let output = child
        .wait_with_output()
        .map_err(|_| "gh request failed".to_owned())?;
    sent.map_err(|_| "gh request input failed".to_owned())?;
    if !output.status.success() {
        return Err(format!(
            "gh exited with status {}",
            output.status.code().unwrap_or(-1)
        ));
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "gh returned invalid JSON".to_owned())?;
    Ok(value)
}

// A partial GraphQL response must not finish the initial scan or reset the cursor.
fn check_page(value: Value) -> Result<Value, String> {
    let prs = &value["data"]["repository"]["pullRequests"];
    let info = &prs["pageInfo"];
    if !value["errors"].is_null()
        || !prs["nodes"].is_array()
        || !info["hasNextPage"].is_boolean()
        || (info["hasNextPage"] == true && info["endCursor"].as_str().is_none_or(str::is_empty))
    {
        return Err("incomplete GitHub response".into());
    }
    Ok(value)
}

fn ci_status(pr: &Value, head: &str) -> Option<String> {
    let commit = &pr["commits"]["nodes"][0]["commit"];
    if commit["oid"].as_str() != Some(head) {
        return None;
    }
    match commit["statusCheckRollup"]["state"].as_str()? {
        "PENDING" | "EXPECTED" => Some("pending".into()),
        "SUCCESS" => Some("success".into()),
        "FAILURE" | "ERROR" => Some("failure".into()),
        _ => None,
    }
}

fn parse_page(value: &Value, repo: &str, state: &mut State) -> Vec<Observation> {
    let mut out = Vec::new();
    let prs = &value["data"]["repository"]["pullRequests"];
    let Some(nodes) = prs["nodes"].as_array() else {
        return out;
    };
    for pr in nodes {
        let Some(number) = pr["number"].as_u64() else {
            continue;
        };
        let Some(head) = pr["headRefOid"].as_str() else {
            continue;
        };
        let id = format!("{repo}#{number}");
        let prev = state.checks.get(&id);
        if let Some(status) = ci_status(pr, head) {
            if prev.is_some_and(|(old_head, old_status)| old_head != head || old_status != &status)
            {
                out.push(Observation {
                    key: format!("{id}:ci"),
                    revision: format!("{head}:{status}"),
                    event: "pr.ci_changed",
                    fact: ExternalFact {
                        pr: Some(id.clone()),
                        head_sha: Some(head.into()),
                        status: Some(status.clone()),
                        ..Default::default()
                    },
                });
            }
            state.checks.insert(id.clone(), (head.into(), status));
        }
        if state.initialized
            && pr["state"].as_str() == Some("MERGED")
            && !pr["mergedAt"].is_null()
            && state.merged.get(&id).is_none_or(|known| known != head)
        {
            out.push(Observation {
                key: format!("{id}:merged"),
                revision: head.into(),
                event: "pr.mergeable",
                fact: ExternalFact {
                    pr: Some(id.clone()),
                    head_sha: Some(head.into()),
                    status: Some("merged".into()),
                    ..Default::default()
                },
            });
            state.merged.insert(id, head.into());
        } else if pr["state"].as_str() == Some("MERGED") {
            state.merged.entry(id).or_insert_with(|| head.into());
        }
    }
    out
}

pub(super) fn poll(repo: &str, now: i64, state: &mut State) -> Vec<Observation> {
    poll_with(repo, now, state, command_page)
}

fn poll_with<F>(repo: &str, now: i64, state: &mut State, mut fetch: F) -> Vec<Observation>
where
    F: FnMut(&str, Option<&str>) -> Result<Value, String>,
{
    if now < state.backoff_until
        || (state.last_poll_at != 0 && now.saturating_sub(state.last_poll_at) < MIN_POLL_MS)
    {
        return Vec::new();
    }
    state.last_poll_at = now;
    let mut observations = Vec::new();
    for _ in 0..MAX_PAGES {
        let page = match fetch(repo, state.after.as_deref()).and_then(check_page) {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!("GitHub alert source poll failed: {error}");
                state.failures = state.failures.saturating_add(1);
                state.backoff_until = now.saturating_add(MIN_POLL_MS << state.failures.min(4));
                return observations;
            }
        };
        observations.extend(parse_page(&page, repo, state));
        let page_info = &page["data"]["repository"]["pullRequests"]["pageInfo"];
        if page_info["hasNextPage"] == false {
            state.after = None;
            state.initialized = true;
            break;
        }
        state.after = page_info["endCursor"].as_str().map(str::to_owned);
    }
    state.failures = 0;
    state.backoff_until = 0;
    observations
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(
        number: u64,
        head: &str,
        state: &str,
        merged: bool,
        ci: &str,
        has_next: bool,
        cursor: &str,
    ) -> Value {
        let pr = serde_json::json!({
            "number": number, "headRefOid": head, "state": state,
            "mergedAt": merged.then_some("2026-01-01"),
            "commits": {"nodes":[{"commit":{"oid":head,"statusCheckRollup":{"state":ci}}}]}
        });
        serde_json::json!({"data":{"repository":{"pullRequests":{
            "nodes":[pr], "pageInfo":{"hasNextPage":has_next,"endCursor":cursor}
        }}}})
    }

    #[test]
    fn ci_changes_and_merge_include_head() {
        let mut state = State::default();
        let first = page(1, "abcdef0123", "OPEN", false, "PENDING", false, "");
        assert!(parse_page(&first, "org/repo", &mut state).is_empty());
        let second = page(1, "abcdef0123", "OPEN", false, "SUCCESS", false, "");
        let events = parse_page(&second, "org/repo", &mut state);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "pr.ci_changed");
        assert_eq!(events[0].fact.head_sha.as_deref(), Some("abcdef0123"));
        state.initialized = true;
        let merged = page(1, "abcdef0123", "MERGED", true, "SUCCESS", false, "");
        assert_eq!(
            parse_page(&merged, "org/repo", &mut state)[0]
                .fact
                .status
                .as_deref(),
            Some("merged")
        );
        assert!(parse_page(&merged, "org/repo", &mut state).is_empty());
    }

    #[test]
    fn fake_gh_paginates_and_recovers_after_error() {
        let mut state = State::default();
        state
            .checks
            .insert("org/repo#1".into(), ("abcdef0123".into(), "pending".into()));
        state.initialized = true;
        let first = page(1, "abcdef0123", "OPEN", false, "SUCCESS", true, "cursor");
        let second = page(2, "fedcba0123", "MERGED", true, "SUCCESS", false, "");
        let out = poll_with("org/repo", 1000, &mut state, |_, after| {
            if after.is_some() {
                Ok(serde_json::json!({"errors":[{"type":"RATE_LIMITED"}]}))
            } else {
                Ok(first.clone())
            }
        });
        assert!(out.iter().any(|e| e.key == "org/repo#1:ci"));
        assert_eq!(state.after.as_deref(), Some("cursor"));
        let restart = |state: &State| -> State {
            serde_json::from_slice(&serde_json::to_vec(state).unwrap()).unwrap()
        };
        let mut state = restart(&state);
        assert!(poll_with("org/repo", 61_000, &mut state, |_, _| panic!("backoff")).is_empty());
        let out = poll_with("org/repo", 121_000, &mut state, |_, cursor| {
            assert_eq!(cursor, Some("cursor"));
            Ok(second.clone())
        });
        assert!(out.iter().any(|e| e.key == "org/repo#2:merged"));
        assert_eq!(state.after, None);
        assert_eq!(state.failures, 0);
        let mut state = restart(&state);
        assert!(poll_with("org/repo", 181_000, &mut state, |_, cursor| {
            Ok(if cursor.is_some() {
                second.clone()
            } else {
                first.clone()
            })
        })
        .is_empty());
    }

    #[test]
    fn head_replacement_and_failure_are_distinct_from_the_baseline() {
        let mut state = State::default();
        for (now, head, ci, expected) in [
            (1, "abcdef0123", "PENDING", None),
            (60_001, "9876543210", "PENDING", Some("pending")),
            (120_001, "9876543210", "FAILURE", Some("failure")),
            (180_001, "9876543210", "FAILURE", None),
        ] {
            let out = poll_with("org/repo", now, &mut state, |_, _| {
                Ok(page(1, head, "OPEN", false, ci, false, ""))
            });
            assert_eq!(out.first().and_then(|e| e.fact.status.as_deref()), expected);
            if let Some(event) = out.first() {
                assert_eq!(event.fact.head_sha.as_deref(), Some(head));
            }
        }
    }
}
