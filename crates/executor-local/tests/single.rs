//! One job, with its inputs already here, as a worker on AWS runs it.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use executor_local::{Attempt, Single, Stop, archive};
use pipeline_api::*;
use pipeline_ir::{Id, Origin, Start};

fn folder(name: &str) -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("single-{name}"));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn single(name: &str, job: &str, define: impl FnOnce(&Pipeline)) -> Single {
    let mut evaluation = Pipelines::new().add("test", define).evaluate();
    let evaluated = evaluation.pipelines.remove(0);
    assert_eq!(evaluated.mistakes, []);
    Single {
        pipeline: pipeline_ir::parse(&evaluated.document.unwrap().to_string()).unwrap(),
        job: Id::try_from(job.to_string()).unwrap(),
        state: folder(name),
        start: Start {
            event: "manual".into(),
            branch: "main".into(),
            parameters: BTreeMap::new(),
        },
        secrets: BTreeMap::new(),
        run_id: "run".into(),
        commit: "abc".into(),
        attempt: 2,
        use_caches: true,
        bring: None,
        begun: Arc::default(),
    }
}

fn run(single: Single) -> (Attempt, String) {
    let lines = Arc::new(Mutex::new(String::new()));
    let to = lines.clone();
    let outcome = single.run(&Stop::default(), move |line| {
        *to.lock().unwrap() += &format!("{line}\n");
    });
    let lines = lines.lock().unwrap().clone();
    (outcome, lines)
}

#[test]
fn a_job_uses_what_was_put_there_and_leaves_its_outputs() {
    let single = single("whole", "take", |p| {
        p.on_request();
        let source = p.source("code");
        let make = p.job("make", Machine::any());
        make.run("a", "exit 9");
        let page = make.file("page", "out/page.txt");
        let take = p.job("take", Machine::any());
        take.input(&source, "code").input(&page, "got");
        take.run(
            "b",
            sh("cat code/file got; echo $N $R; mkdir new; echo x > new/y")
                .env("N", Context::Attempt)
                .env("R", Context::RunId),
        );
        take.directory("new", "new");
    });
    let inputs = single.pipeline.jobs[&single.job].inputs.clone();
    for input in &inputs {
        let path = single.input_path(&input.from);
        let (path, text) = match input.from {
            Origin::Source(_) => (path.join("file"), "source\n"),
            Origin::JobOutput(_) => (path, "output\n"),
        };
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let new = single.output_path(&Id::try_from("new".to_string()).unwrap());
    let (outcome, lines) = run(single);
    assert_eq!(outcome, Attempt::Succeeded, "{lines}");
    assert_eq!(lines, "== b\nsource\noutput\n2 run\n");
    assert_eq!(fs::read_to_string(new.join("y")).unwrap(), "x\n");
}

#[test]
fn a_failed_job_is_not_tried_again_here() {
    let single = single("once", "job", |p| {
        p.on_request();
        let job = p.job("job", Machine::any());
        job.retry_failure(3).run("a", "echo once; exit 3");
    });
    let (outcome, lines) = run(single);
    assert_eq!(outcome, Attempt::Failed("'a' exited with 3".into()));
    assert_eq!(lines.matches("once").count(), 1);
}

#[test]
fn an_archive_gives_back_what_went_in() {
    let folder = folder("archive");
    let from = folder.join("App.app");
    fs::create_dir_all(from.join("empty")).unwrap();
    fs::write(from.join("tool"), "x").unwrap();
    let mut mode = fs::metadata(from.join("tool")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o750);
    fs::set_permissions(from.join("tool"), mode).unwrap();
    symlink("../nowhere", from.join("link")).unwrap();
    fs::write(from.join(".hidden"), "").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(9999);
    let tool = fs::File::open(from.join("tool")).unwrap();
    tool.set_modified(old).unwrap();

    let file = folder.join("a.tar.gz");
    archive::pack(&from, &file).unwrap();
    for new in [false, true] {
        let to = folder.join(format!("to-{new}"));
        archive::unpack(&file, &to, new).unwrap();
        let app = to.join("App.app");
        assert!(app.join("empty").is_dir() && app.join(".hidden").is_file());
        assert_eq!(
            fs::read_link(app.join("link")).unwrap(),
            PathBuf::from("../nowhere")
        );
        let made = fs::metadata(app.join("tool")).unwrap();
        assert_eq!(made.mode() & 0o777, 0o750);
        let age = made.modified().unwrap().elapsed().unwrap().as_secs();
        assert_eq!(age < 1000, new, "{age}");
    }
    archive::pack_contents(&from, &file).unwrap();
    archive::unpack(&file, &folder.join("flat"), true).unwrap();
    assert!(folder.join("flat/tool").is_file());
    let hash = archive::hash(&folder.join("flat/tool")).unwrap();
    assert!(hash.starts_with("2d711642b726b044"), "{hash}");
}
