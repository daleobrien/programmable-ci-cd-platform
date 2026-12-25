//! `pipe compile`: writes workflows, or checks the ones already there.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::ExitCode;

use backend_github::{compile, is_generated, wants};
use clap::{Args, ValueEnum};
use pipeline_ir::Pipeline;

use crate::project::choose;

const FOLDER: &str = ".github/workflows";

#[derive(Args)]
pub struct Options {
    /// One pipeline, rather than every one with settings for the target
    pipeline: Option<String>,
    #[arg(long, value_enum)]
    target: Target,
    /// Write nothing, and fail if what's there is out of date
    #[arg(long)]
    check: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Target {
    Github,
}

pub fn github(root: &Path, pipelines: &[Pipeline], options: &Options) -> Result<ExitCode, String> {
    let Target::Github = options.target;
    let chosen: Vec<&Pipeline> = match &options.pipeline {
        Some(name) => vec![choose(pipelines, Some(name))?],
        None => pipelines.iter().filter(|p| wants(p)).collect(),
    };
    if chosen.is_empty() {
        return Err("error: no pipeline is for GitHub; name one, or give it \
                    settings: p.extension(\"github\", json!({}))"
            .into());
    }

    let mut files = BTreeMap::new();
    let mut errors = Vec::new();
    for pipeline in &chosen {
        let name = &pipeline.name;
        match compile(pipeline) {
            Ok(workflow) => {
                for warning in workflow.warnings {
                    eprintln!("warning: {name}: {warning}");
                }
                files.insert(format!("{name}.yml"), workflow.yaml);
            }
            Err(problems) => {
                errors.extend(problems.iter().map(|p| format!("error: {name}: {p}")));
            }
        }
    }
    // All or nothing, so what's there is never half of an update.
    let folder = root.join(FOLDER);
    let mut stale = Vec::new();
    for (file, yaml) in &files {
        match read(&folder.join(file))? {
            Some(there) if there == *yaml => {}
            Some(there) if !is_generated(&there) => errors.push(format!(
                "error: {FOLDER}/{file} wasn't made by pipe, so it won't be replaced"
            )),
            _ => stale.push(file),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }

    // Left by a pipeline since renamed or removed, and still run by GitHub.
    let mut left = Vec::new();
    if options.pipeline.is_none() {
        for file in workflows(&folder)? {
            if !files.contains_key(&file)
                && read(&folder.join(&file))?.is_some_and(|t| is_generated(&t))
            {
                left.push(format!(
                    "{FOLDER}/{file} is from a pipeline that's gone; delete it"
                ));
            }
        }
    }

    if options.check {
        let mut wrong: Vec<String> = stale
            .iter()
            .map(|file| {
                format!("error: {FOLDER}/{file} is out of date; run: pipe compile --target github")
            })
            .collect();
        wrong.extend(left.iter().map(|l| format!("error: {l}")));
        if !wrong.is_empty() {
            return Err(wrong.join("\n"));
        }
        println!("{} up to date", count(files.len()));
        return Ok(ExitCode::SUCCESS);
    }
    for warning in left {
        eprintln!("warning: {warning}");
    }
    let failed = |e| format!("error: can't write to {}: {e}", folder.display());
    fs::create_dir_all(&folder).map_err(failed)?;
    for file in &stale {
        fs::write(folder.join(file), &files[*file]).map_err(failed)?;
        println!("wrote {FOLDER}/{file}");
    }
    if stale.is_empty() {
        println!("{} already up to date", count(files.len()));
    }
    Ok(ExitCode::SUCCESS)
}

fn count(n: usize) -> String {
    match n {
        1 => "1 workflow is".into(),
        n => format!("{n} workflows are"),
    }
}

/// A file's text, if it's there.
fn read(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("error: can't read {}: {e}", path.display())),
    }
}

fn workflows(folder: &Path) -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("error: can't read {}: {e}", folder.display())),
    };
    let names = entries.filter_map(|e| e.ok()?.file_name().into_string().ok());
    let mut names: Vec<String> = names
        .filter(|n| n.ends_with(".yml") || n.ends_with(".yaml"))
        .collect();
    names.sort();
    Ok(names)
}
