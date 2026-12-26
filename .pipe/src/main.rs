//! This repository's own pipelines. GitHub runs them, so that a platform that
//! is broken can still be fixed by a push.
//!
//! After a change here, run: cargo run -p pipe-cli -- compile --target github

use std::process::ExitCode;

use pipeline_api::*;

/// Where install.sh sets the platform up.
const REGION: &str = "ap-southeast-4";

fn main() -> ExitCode {
    Pipelines::new().add("ci", ci).add("deploy", deploy).write()
}

/// What a pull request must pass.
fn ci(p: &Pipeline) {
    p.on_pull_request();
    p.extension("github", json!({}));
    p.concurrency(Concurrency::group("ci").per_branch().cancel_in_progress());
    let source = p.source("pipe");
    check(p, &source);
    test_aws(p, &source);
}

/// Puts every push to main on AWS.
fn deploy(p: &Pipeline) {
    p.on_push(["main"]).on_request();
    p.extension("github", json!({}));
    // One at a time, and never stopped half way.
    p.concurrency(Concurrency::group("deploy"));
    let source = p.source("pipe");
    let role = p.secret(
        "aws-deploy-role",
        "The role to deploy as. install.sh sets it",
    );

    let checked = check(p, &source);
    let tested = test_aws(p, &source);
    let programs = build(p, &source);

    // It runs only what was built, so that nothing being compiled can use
    // its way into AWS.
    let deploy = p.job("deploy", Machine::linux(Arch::X86_64));
    deploy.description("Update the platform's stacks on AWS");
    deploy.extension("github", json!({ "id_token": true }));
    deploy.external_effects().timeout(minutes(110));
    deploy
        .when(branch().equals("main"))
        .needs(&checked)
        .needs(&tested);
    deploy.input(&programs, "programs");
    // GitHub says who this is, and AWS gives it two hours as the role.
    deploy
        .run(
            "deploy",
            r#"token=$(curl -fsS -H "Authorization: bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
  "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=sts.amazonaws.com" | jq -er .value)
keys=$(aws sts assume-role-with-web-identity --role-arn "$ROLE" \
  --role-session-name "pipe-$COMMIT" --web-identity-token "$token" --duration-seconds 7200 \
  --query 'Credentials.[AccessKeyId,SecretAccessKey,SessionToken]' --output text)
read -r AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN <<<"$keys"
export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN
account=$(cut -d: -f5 <<<"$ROLE")
programs/pipe-aws deploy --from programs --region "$AWS_REGION" --account "$account""#,
        )
        .env("ROLE", &role)
        .env("COMMIT", Context::Commit)
        .env("AWS_REGION", REGION);
}

fn check(p: &Pipeline, source: &Source) -> Job {
    let job = p.job("check", Machine::linux(Arch::X86_64));
    job.description("Format, lint and test, and see that the workflows are up to date");
    rust(&job, source, "cargo-small");
    job.run(
        "format",
        "cargo fmt --all --check\ncargo fmt --manifest-path .pipe/Cargo.toml --check",
    );
    small(&job.run(
        "clippy",
        "cargo clippy --locked --workspace --all-targets -- -D warnings",
    ));
    small(&job.run("test", "cargo test --locked --workspace"));
    small(&job.run(
        "workflows",
        "cargo run --locked -p pipe-cli -- --locked compile --target github --check",
    ));
    job
}

/// The tests that `cargo test` leaves out, as they need something to act like
/// AWS. Nothing here can reach the real one.
fn test_aws(p: &Pipeline, source: &Source) -> Job {
    let job = p.job("test-aws", Machine::linux(Arch::X86_64));
    job.description("Test the AWS parts against Moto, which stands in for it");
    rust(&job, source, "cargo-small");
    job.run(
        "tools",
        "python3 -m venv ../tools
../tools/bin/pip install --quiet --require-hashes --only-binary :all: -r .pipe/test-tools.txt",
    );
    // In one command, as what a command leaves running is stopped. The tests
    // that are skipped build every program for AWS, which the build job does.
    let test = job.run(
        "test",
        r#"../tools/bin/moto_server -p 5555 >../moto.log 2>&1 &
trap "kill $!" EXIT
curl -fsS --retry 30 --retry-delay 1 --retry-connrefused -o /dev/null "$PIPE_TEST_AWS/moto-api/"
cargo test --locked --workspace -- --ignored --skip installing"#,
    );
    small(&test).env("PIPE_TEST_AWS", "http://127.0.0.1:5555");
    job
}

/// Everything that a deployment uses.
fn build(p: &Pipeline, source: &Source) -> Output {
    let job = p.job("build", Machine::linux(Arch::X86_64));
    job.description("Build the programs that run on AWS, and the one that deploys them");
    rust(&job, source, "cargo");
    job.run(
        "tools",
        "python3 -m venv ../tools
../tools/bin/pip install --quiet --require-hashes --only-binary :all: -r .pipe/build-tools.txt",
    );
    job.run(
        "build",
        r#"export PATH="$PWD/../tools/bin:$PATH"
cargo build --release --locked -p infrastructure
target/release/pipe-aws build programs
cp target/release/pipe-aws programs/"#,
    );
    job.directory("programs", "pipe/programs").keep_days(7)
}

/// Has Cargo leave out what only a debugger or a later build in the same folder
/// would use. That is over half of a cache, and GitHub keeps 10 GB in all. Each
/// command of a job needs it, or Cargo builds everything twice.
fn small(action: &Action) -> &Action {
    action
        .env("CARGO_PROFILE_DEV_DEBUG", "0")
        .env("CARGO_INCREMENTAL", "0")
}

/// The cache's name is part of its key, so a new one is needed when what the
/// job builds changes, but Cargo.lock doesn't.
fn rust(job: &Job, source: &Source, cache: &str) {
    // From nothing a job takes 10 to 20 minutes, nearly all of it on
    // dependencies that a change to Cargo.lock leaves as they were.
    job.extension("github", json!({ "older_caches": true }));
    job.input(source, "pipe").working_directory("pipe");
    job.toolchain_file("pipe/rust-toolchain.toml");
    job.cache(
        cache,
        DependencyCache::new()
            .home_path(".cargo/registry")
            .workspace_path("pipe/target")
            .key_file("pipe/Cargo.lock")
            .key_file("pipe/rust-toolchain.toml"),
    );
}
