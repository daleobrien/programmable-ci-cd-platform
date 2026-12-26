//! The client, against a stand-in for GitHub.

mod fake;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fake::{APP, GitHub, INSTALLATION, archive, branch, pull};
use github::{
    App, Button, Check, Conclusion, Merge, Repository, State, created, is_organisation,
    is_repository,
};
use links::Refused;
use serde_json::json;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn app(github: &GitHub) -> App {
    App::new(&github.url, APP, &github.key).unwrap()
}

fn thing() -> Repository {
    Repository {
        id: 1,
        full_name: "someone/thing".into(),
    }
}

fn temporary(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("pipe-github-{}-{name}", std::process::id()))
}

/// Each path, with how it runs and what is in it.
fn files(archive: &[u8]) -> BTreeMap<String, (u32, String)> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut files = BTreeMap::new();
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().display().to_string();
        let mode = entry.header().mode().unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
        files.insert(path, (mode, text));
    }
    files
}

#[test]
fn an_app_can_be_made_once_with_a_code() {
    let github = GitHub::new();
    for code in ["", "wrong", "../users/someone", "a?b"] {
        assert!(matches!(created(&github.url, code), Err(Refused::Final(_))));
    }
    let made = created(&github.url, fake::CODE).unwrap();
    assert_eq!((made.id, &*made.slug), (APP, "pipe-someone"));
    // What it's given works.
    let app = App::new(&github.url, made.id, &made.pem).unwrap();
    assert_eq!(app.installations().unwrap()[0].account.login, "someone");
    assert!(created(&github.url, fake::CODE).is_err());
    assert!(is_organisation(&github.url, "company").unwrap());
    assert!(!is_organisation(&github.url, "someone").unwrap());
}

#[test]
fn only_the_apps_own_key_will_do() {
    let (github, other) = (GitHub::new(), GitHub::new());
    let wrong = App::new(&github.url, APP, &other.key).unwrap();
    assert!(matches!(wrong.installations(), Err(Refused::Final(_))));
    let wrong = App::new(&github.url, APP + 1, &github.key).unwrap();
    assert!(wrong.installations().is_err());
    // And one that is no key isn't shown.
    for key in ["a secret", "-----BEGIN-----\nYSBzZWNyZXQ=\n-----END-----"] {
        let why = App::new(&github.url, APP, key).err().unwrap();
        assert!(why.starts_with("the App's key isn't"), "{why}");
    }
}

#[test]
fn a_token_is_for_one_repository_and_to_read() {
    let github = GitHub::new();
    github
        .state()
        .branches
        .insert(1, vec![branch("main", COMMIT)]);
    github
        .state()
        .branches
        .insert(2, vec![branch("main", COMMIT)]);
    let app = app(&github);
    let token = app.token(INSTALLATION, &thing()).unwrap();
    assert_eq!(token.branches().unwrap()[0].commit, COMMIT);
    let asked = github.state().asked.clone();
    assert_eq!(
        asked,
        [
            "POST /app/installations/70/access_tokens",
            "GET /repositories/1/branches?per_page=100&page=1",
        ]
    );
}

#[test]
fn a_long_list_is_read_to_its_end() {
    let github = GitHub::new();
    let repositories = (0..250).map(|n| (n, format!("someone/{n}"))).collect();
    github.state().repositories = repositories;
    let branches = (0..200).map(|n| branch(&n.to_string(), COMMIT)).collect();
    github.state().branches.insert(1, branches);
    let app = app(&github);
    let all = app.repositories(INSTALLATION).unwrap();
    assert_eq!((all.len(), &*all[249].full_name), (250, "someone/249"));
    let token = app.token(INSTALLATION, &thing()).unwrap();
    assert_eq!(token.branches().unwrap().len(), 200);
}

#[test]
fn a_pull_request_from_a_fork_is_told_apart() {
    let github = GitHub::new();
    let pulls = vec![
        pull(1, COMMIT, Some(1), 1),
        pull(2, COMMIT, Some(9), 1),
        // The fork has been deleted.
        pull(3, COMMIT, None, 1),
    ];
    github.state().pulls.insert(1, pulls);
    let app = app(&github);
    let all = app.token(INSTALLATION, &thing()).unwrap().pull_requests();
    let forks: Vec<bool> = all.unwrap().iter().map(|p| p.from_fork).collect();
    assert_eq!(forks, [false, true, true]);
}

#[test]
fn a_merge_is_what_github_says_now() {
    let github = GitHub::new();
    github
        .state()
        .pulls
        .insert(1, vec![pull(1, COMMIT, Some(1), 1)]);
    let app = app(&github);
    let token = app.token(INSTALLATION, &thing()).unwrap();
    // The old commit is still there while it works out the new one.
    for (mergeable, commit, expect) in [
        (json!(null), json!(null), Merge::NotYet),
        (json!(null), json!("old"), Merge::NotYet),
        (json!(true), json!("new"), Merge::Commit("new".into())),
        (json!(false), json!("old"), Merge::Conflicts),
    ] {
        let mut state = github.state();
        let pull = &mut state.pulls.get_mut(&1).unwrap()[0];
        pull["mergeable"] = mergeable;
        pull["merge_commit_sha"] = commit;
        drop(state);
        let (pull, merge) = token.merge(1).unwrap();
        assert_eq!((&*pull.head, merge), (COMMIT, expect));
    }
    assert!(matches!(token.merge(2), Err(Refused::Final(_))));
}

#[test]
fn a_source_has_only_its_files() {
    let github = GitHub::new();
    let there = [
        ("a.txt", "one"),
        ("run.sh", "#!/bin/sh"),
        (".pipe/Cargo.toml", "[package]"),
        (".pipe/src/main.rs", "fn main() {}"),
        (".pipeline", "not it"),
    ];
    let later = COMMIT.replace('0', "9");
    let mut state = github.state();
    state.sources.insert(COMMIT.into(), archive(COMMIT, &there));
    // Another commit, that changes one file.
    let mut changed = there;
    changed[0].1 = "two";
    state
        .sources
        .insert(later.clone(), archive(&later, &changed));
    drop(state);
    let app = app(&github);
    let token = app.token(INSTALLATION, &thing()).unwrap();
    let mut pipes = Vec::new();
    for commit in [COMMIT, &later] {
        let to = temporary(commit);
        // If the server it's sent on to were given the token, it would refuse.
        token.source(commit, &to).unwrap();
        let source = std::fs::read(&to).unwrap();
        std::fs::remove_file(&to).unwrap();
        let mut pipe = Vec::new();
        assert_eq!(
            github::part(&*source, Path::new(".pipe"), &mut pipe).unwrap(),
            2
        );
        let found = files(&source);
        assert_eq!(found.len(), 5);
        assert_eq!(found["run.sh"], (0o755, "#!/bin/sh".into()));
        assert_eq!(found["a.txt"].0, 0o644);
        let names: Vec<String> = files(&pipe).into_keys().collect();
        assert_eq!(names, [".pipe/Cargo.toml", ".pipe/src/main.rs"]);
        pipes.push(pipe);
    }
    // Byte for byte, so that its hash is the same.
    assert_eq!(pipes[0], pipes[1]);

    for wrong in ["main", "../../user", ""] {
        assert!(token.source(wrong, &temporary("wrong")).is_err());
    }
}

#[test]
fn an_archive_with_a_bad_path_is_refused() {
    let zip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(zip);
    let mut header = tar::Header::new_ustar();
    // The library wouldn't write it any other way.
    header.as_mut_bytes()[..11].copy_from_slice(b"top/../../x");
    header.set_size(0);
    header.set_cksum();
    tar.append(&header, std::io::empty()).unwrap();
    let bad = tar.into_inner().unwrap().finish().unwrap();
    assert!(github::without_top(&*bad, Vec::new()).is_err());
    let empty = archive(COMMIT, &[]);
    assert!(github::without_top(&*empty, Vec::new()).is_err());
}

#[test]
fn too_many_requests_is_not_a_refusal() {
    let github = GitHub::new();
    let app = app(&github);
    for (status, for_now) in [(403, true), (429, true), (502, true), (404, false)] {
        github.state().fails_with = Some(status);
        let why = app.installations().unwrap_err();
        assert_eq!(matches!(why, Refused::ForNow(_)), for_now, "{status}");
    }
}

#[test]
fn names_that_are_not_repositories_are_refused() {
    assert!(is_repository("some-one/a.thing_2"));
    for wrong in [
        "", "thing", "/thing", "a/", "a/b/c", "a/..", "a/b?c", "a/b c",
    ] {
        assert!(!is_repository(wrong), "{wrong}");
    }
}

#[test]
fn a_check_says_how_something_goes() {
    let github = GitHub::new();
    let token = app(&github).token(INSTALLATION, &thing()).unwrap();
    let cancel = Button {
        label: "Cancel",
        description: "Stop it",
        identifier: "cancel",
    };
    let mut check = Check {
        name: "ci / build".into(),
        head: COMMIT.into(),
        external_id: "run/build".into(),
        state: State::InProgress,
        title: "Running".into(),
        summary: "é".repeat(70_000),
        text: None,
        button: Some(cancel),
        started: Some("2026-01-01T00:00:00Z".into()),
        ended: None,
    };
    let id = token.create_check(&check).unwrap();
    let there = github.state().checks[0].clone();
    assert_eq!(there["status"], "in_progress");
    assert_eq!(there["actions"][0]["identifier"], "cancel");
    // GitHub refuses more than 65,535.
    let summary = there["output"]["summary"].as_str().unwrap();
    assert_eq!(summary.chars().count(), 65_000);

    check.state = State::Over(Conclusion::Failure);
    check.button = None;
    token.update_check(id, &check).unwrap();
    let there = github.state().checks[0].clone();
    assert_eq!(
        (&there["status"], &there["conclusion"]),
        (&"completed".into(), &"failure".into())
    );
    // The old button would stay otherwise.
    assert_eq!(there["actions"], json!([]));
    let expect = [(id, "run/build".to_string())];
    assert_eq!(token.checks(COMMIT).unwrap(), expect);
    assert_eq!(token.checks(&"a".repeat(40)).unwrap(), []);
    assert!(matches!(
        token.update_check(99, &check),
        Err(Refused::Final(_))
    ));
}

#[test]
fn only_some_people_can_write() {
    let github = GitHub::new();
    for (n, may) in ["admin", "write", "read", "none"].iter().enumerate() {
        let one = (format!("p-{may}"), n as u64, may.to_string());
        github.state().people.push(one);
    }
    let token = app(&github).token(INSTALLATION, &thing()).unwrap();
    assert!(token.can_write("p-admin", 0).unwrap());
    assert!(token.can_write("p-write", 1).unwrap());
    // Someone else has the name now.
    assert!(!token.can_write("p-write", 0).unwrap());
    assert!(!token.can_write("p-read", 2).unwrap());
    assert!(!token.can_write("p-none", 3).unwrap());
    let asked = github.state().asked.len();
    for name in ["", "../p-admin", "a/b", "a?b"] {
        assert!(!token.can_write(name, 0).unwrap());
    }
    assert_eq!(github.state().asked.len(), asked);
}

#[test]
fn what_github_sent_can_be_read_back() {
    let github = GitHub::new();
    let app = app(&github);
    assert_eq!(app.deliveries("2026-01-01T00:00:00Z").unwrap().len(), 0);
    for n in 0..250 {
        let at = format!("2026-01-{:02}T00:00:00Z", 1 + n / 10);
        let payload = json!({ "action": "a", "repository": { "id": 1 }, "n": n });
        let sent = fake::delivery(n, "check_run", &at, &payload);
        github.state().deliveries.push(sent);
    }
    let all = app.deliveries("2026-01-01T00:00:00Z").unwrap();
    assert_eq!(all.len(), 250);
    assert_eq!((all[0].id, all[249].id), (249, 0));
    // It asks for no more pages than it has to.
    let asked = github.state().asked.len();
    let some = app.deliveries("2026-01-25T00:00:00Z").unwrap();
    assert_eq!(some.len(), 10);
    assert_eq!(github.state().asked.len(), asked + 1);
    assert_eq!(some[0].repository_id, Some(1));
    assert_eq!(app.delivered(some[0].id).unwrap()["n"], 249);
}
