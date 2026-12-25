//! eCad's pipelines. To use them, this folder goes in eCad's repository.

use std::process::ExitCode;

use pipeline_api::*;

/// The crates that build without a GUI.
const CORE: &str = "-p ecad-core -p ecad-api -p ecad-server -p ecad-eval";

fn main() -> ExitCode {
    Pipelines::new()
        .add("ecad-ci", ci)
        .add("ecad-publish-web", publish_web)
        // Like the runs saved in `evals/`, so that times can be compared.
        .add("ecad-routing-eval", |p| {
            routing_eval(p, "c8g.24xlarge", 96, 64)
        })
        // Costs less, for a few more minutes.
        .add("ecad-routing-eval-small", |p| {
            routing_eval(p, "c8g.12xlarge", 48, 48)
        })
        .write()
}

/// What every change must pass.
fn ci(p: &Pipeline) {
    p.on_push(["main"]).on_pull_request();
    github(p);
    p.concurrency(
        Concurrency::group("ecad-ci")
            .per_branch()
            .cancel_in_progress(),
    );
    let ecad = p.source("ecad");

    mac_app(p, &ecad);
    core_tests(p, &ecad, "core-x86", Arch::X86_64);
    core_tests(p, &ecad, "core-arm", Arch::Aarch64);
    web_page(p, &ecad);

    let cases = p.job("routing-cases", Machine::any().cpus(4).memory_gib(8));
    cases.description("Route small boards with known answers");
    rust(&cases, &ecad);
    cases.run(
        "cases",
        "cargo run --locked --release -p ecad-eval -- cases",
    );
}

/// Puts eCad in the browser.
fn publish_web(p: &Pipeline) {
    p.on_request();
    github(p);
    p.concurrency(Concurrency::group("ecad-publish-web"));
    let ecad = p.source("ecad");
    let account = p.text_parameter("cloudflare-account-id", "Cloudflare account to publish to");
    let token = p.secret(
        "cloudflare-api-token",
        "Workers Scripts: Edit, and Workers Routes: Edit",
    );

    let core = core_tests(p, &ecad, "core-x86", Arch::X86_64);
    let page = web_page(p, &ecad);

    let publish = p.job("publish", Machine::linux(Arch::Any));
    publish.description("Publish to Cloudflare and check the site");
    publish.external_effects().timeout(minutes(15));
    publish.when(branch().equals("main")).needs(&core);
    publish.toolchain_file("ecad/rust-toolchain.toml");
    publish
        .input(&ecad, "ecad")
        .input(&page, "ecad/build/web")
        .working_directory("ecad");
    publish.run(
        "fingerprint",
        "python3 web/fingerprint.py build/web build/site",
    );
    publish
        .run(
            "deploy",
            "npx --yes wrangler@4 deploy --config web/wrangler.jsonc",
        )
        .env("CLOUDFLARE_API_TOKEN", &token)
        .env("CLOUDFLARE_ACCOUNT_ID", &account);
    publish.run("check", "web/check_site.sh https://ecad.do.id.au");
}

/// Routes a corpus of real boards, on one large machine. Each board has a
/// thread, and they need under 1 GiB each.
fn routing_eval(p: &Pipeline, kind: &str, cpus: u64, at_once: i64) {
    p.on_request();
    let split = p
        .text_parameter("split", "Which boards to route")
        .choices(["held-out", "train", "quick", "core", "all"])
        .default("core");
    let jobs = p
        .integer_parameter("jobs", "Boards routed at once")
        .range(1..=192)
        .default(at_once);
    let threads = p
        .integer_parameter("threads", "Threads for each board")
        .range(1..=192)
        .default(1);
    let ecad = p.source("ecad");
    let corpus = p
        .git_source(
            "corpus",
            "https://github.com/punkfab/pcb-corpus",
            "1e999b4eefd5fdfcc90dc376d2882390245a8e0d",
        )
        .keep_git(); // the eval records which commit it routed

    let machine = Machine::linux(Arch::Aarch64)
        .cpus(cpus)
        .memory_gib(64)
        .disk_gib(40);
    let eval = p.job("eval", machine);
    eval.description("Route the corpus boards and judge them");
    rust(&eval, &ecad);
    eval.input(&corpus, "pcb-corpus");
    // `core` takes about half an hour, and `all` should take under two. If AWS
    // has no Spot machine it gives one at eight times the price, so this is
    // what limits the cost.
    eval.timeout(hours(3))
        .retry_lost_machine(2)
        .retry_after(seconds(30))
        .checkpoint("ecad/evals/run", minutes(5));
    // Times can only be compared on the same kind of machine.
    eval.extension("aws", json!({ "instance_types": [kind] }));

    eval.run("build", "cargo build --locked --release -p ecad-eval");
    eval.run(
        "run",
        r#"./target/release/ecad-eval run --name run --split "$SPLIT" --jobs "$JOBS" --threads "$THREADS" --resume --corpus "$PWD/../pcb-corpus""#,
    )
    .env("SPLIT", &split)
    .env("JOBS", &jobs)
    .env("THREADS", &threads)
    .env("ECAD_EVAL_COMMIT", Context::Commit)
    .env("ECAD_EVAL_DIRTY", "0")
    .env("ECAD_EVAL_MACHINE", kind);
    eval.directory("results", "ecad/evals/run").keep_days(90);
}

/// What `make check` does, then the app.
fn mac_app(p: &Pipeline, ecad: &Source) -> Output {
    let machine = Machine::macos(Arch::Aarch64).cpus(3).memory_gib(6);
    let job = p.job("mac-app", machine);
    job.description("What make check does, then the app bundle");
    rust(&job, ecad);
    job.run("format", "cargo fmt --all --check");
    job.run("build", "cargo build --locked --workspace");
    job.run("test", "cargo test --locked --workspace");
    job.run(
        "clippy",
        "cargo clippy --locked --workspace --all-targets -- -D warnings",
    );
    job.run("bundle", "make app");
    job.directory("app", "ecad/eCad.app")
}

fn core_tests(p: &Pipeline, ecad: &Source, name: &str, arch: Arch) -> Job {
    let job = p.job(name, Machine::linux(arch).cpus(4).memory_gib(8));
    let arch = match arch {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "aarch64",
        Arch::Any => "any machine",
    };
    job.description(&format!("Test the crates without a GUI on Linux {arch}"));
    rust(&job, ecad);
    job.run("test", &format!("cargo test --locked {CORE}"));
    job.run(
        "clippy",
        &format!("cargo clippy --locked {CORE} --all-targets -- -D warnings"),
    );
    job
}

fn web_page(p: &Pipeline, ecad: &Source) -> Output {
    let job = p.job("web", Machine::linux(Arch::X86_64).cpus(4).memory_gib(8));
    job.description("Build eCad for the browser");
    rust(&job, ecad);
    job.run("build", "make web");
    job.directory("page", "ecad/build/web")
}

/// Has `pipe compile` make a workflow. The repository is public, so its
/// runners are the larger ones.
fn github(p: &Pipeline) {
    p.extension("github", json!({ "public": true }));
}

/// What every job that compiles eCad needs.
fn rust(job: &Job, ecad: &Source) {
    job.input(ecad, "ecad").working_directory("ecad");
    job.toolchain_file("ecad/rust-toolchain.toml");
    job.cache(
        "cargo",
        DependencyCache::new()
            .home_path(".cargo/registry")
            .workspace_path("ecad/target")
            .key_file("ecad/Cargo.lock")
            .key_file("ecad/rust-toolchain.toml"),
    );
}
