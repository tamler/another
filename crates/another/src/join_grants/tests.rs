use super::*;
#[cfg(unix)]
use crate::adapter_stdio::Session;

#[cfg(target_os = "linux")]
#[test]
fn shared_owner_needs_a_distinct_authenticated_login() {
    assert!(owner_login(1001, 1001, 1002));
    assert!(!owner_login(1001, 1002, 1002));
    assert!(!owner_login(1002, 1002, 1002));
    assert!(!owner_login(u32::MAX, u32::MAX, 1002));
    assert!(!owner_login(1001, u32::MAX, 1002));
}

fn decide(store: &Store, id: &str, approve: bool) {
    let action = if approve {
        Action::Approve {
            id: id.into(),
            owner: true,
        }
    } else {
        Action::Revoke {
            id: id.into(),
            owner: true,
        }
    };
    run_with_confirmation(&action, store, false, |owner, _, target| {
        assert!(owner && target == id);
        Ok(())
    })
    .unwrap();
}

fn request_id(home: &Path) -> String {
    let paths: Vec<_> = fs::read_dir(home.join("join-grants"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "request"))
        .collect();
    assert_eq!(paths.len(), 1);
    paths[0].file_stem().unwrap().to_str().unwrap().into()
}

#[cfg(unix)]
#[test]
fn pending_approval_is_specific_to_a_receipt_and_live_sessions_recheck_it() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path();
    let store = Store::open(home).unwrap();
    let ask = || {
        let message = consume(&store, "alice", None).unwrap_err().to_string();
        PathBuf::from(message.split_once("set to ").unwrap().1)
    };
    let receipt = ask();
    let id = request_id(home);
    let other = ask();
    assert!(consume(&store, "alice", Some(&receipt)).is_err());
    assert!(store.contract_actors().unwrap().is_empty());
    decide(&store, &id, true);
    assert!(consume(&store, "bob", Some(&receipt)).is_err());
    assert!(consume(&store, "alice", Some(&other)).is_err());
    let session = Session::enroll(store.clone(), "alice", None, Some(&receipt)).unwrap();
    assert!(consume(&store, "alice", Some(&receipt)).is_err());
    let actor_id = store.joined_actors().unwrap().remove(0).actor_id;
    session.touch().unwrap();
    decide(&store, &actor_id, false);
    assert!(session.touch().is_err());
    assert!(session.alert_access().is_err());
    decide(&store, &actor_id, true);
    session.touch().unwrap();
    session.close().unwrap();
}

#[test]
fn a_native_request_retries_only_with_the_original_private_binding() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path();
    let store = Store::open(home).unwrap();
    let participant = store.enroll_participant().unwrap();
    let other = store.enroll_participant().unwrap();
    let request = |p, key| registration(&store, p, key, "codex", None);
    assert!(request(&participant, "first").is_err());
    let id = request_id(home);
    assert!(request(&participant, "first").is_err());
    assert_eq!(request_id(home), id);
    decide(&store, &id, true);
    assert!(request(&other, "first").is_err());
    assert!(request(&participant, "second").is_err());
    assert!(request(&participant, "first").unwrap());
    assert!(request(&participant, "first").is_err());
}

#[test]
fn revoke_pending_or_already_approved_before_redemption() {
    for approved in [false, true] {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(scratch.path()).unwrap();
        let participant = store.enroll_participant().unwrap();
        let ask = || registration(&store, &participant, "session", "agy", None);
        assert!(ask().is_err());
        let id = request_id(scratch.path());
        if approved {
            decide(&store, &id, true);
        }
        decide(&store, &id, false);
        assert!(ask().is_err());
        assert!(store.contract_actors().unwrap().is_empty());
    }
}

#[test]
fn a_revoked_invite_cannot_be_redeemed_from_a_copy() {
    let scratch = tempfile::tempdir().unwrap();
    let store = Store::open(scratch.path()).unwrap();
    let path = issue_invite(scratch.path(), "worker", 600).unwrap();
    let copy = scratch.path().join("copy");
    fs::copy(&path, &copy).unwrap();
    decide(&store, path.file_stem().unwrap().to_str().unwrap(), false);
    assert!(consume(&store, "worker", Some(&copy)).is_err());
}
