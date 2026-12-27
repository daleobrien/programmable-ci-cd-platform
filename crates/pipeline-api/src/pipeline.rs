//! A pipeline and what it declares.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::panic::Location;
use std::rc::Rc;

use pipeline_ir as ir;
use pipeline_ir::{Id, RelPath};

use crate::condition::{Param, ParamType};
use crate::evaluate::{Evaluated, Mistake, Place};
use crate::job::{Draft, Job, Machine};

pub(crate) type At = &'static Location<'static>;

/// What a pipeline's handles share. A handle keeps this alive, and is known
/// to belong to a pipeline by pointing at the same one.
pub(crate) struct State {
    pub name: String,
    pub mistakes: Vec<Mistake>,
    /// Where each thing was declared, by its path in the IR.
    places: BTreeMap<String, At>,
    /// Names used in place of ones that were refused, so that later uses of
    /// the handle don't report the same mistake again.
    stand_ins: Vec<Id>,
    pub parameters: BTreeMap<Id, ir::Parameter>,
    triggers: Vec<ir::Trigger>,
    pub sources: BTreeMap<Id, ir::Source>,
    secrets: BTreeMap<Id, ir::Secret>,
    concurrency: Option<ir::Concurrency>,
    pub jobs: BTreeMap<Id, Draft>,
    extensions: ir::Extensions,
}

pub(crate) type Shared = Rc<RefCell<State>>;

impl State {
    pub fn mistake(&mut self, at: &str, message: impl Into<String>, place: At) {
        self.mistakes.push(Mistake {
            at: at.into(),
            message: message.into(),
            place: Some(place.into()),
        });
    }

    pub fn stand_in(&mut self) -> Id {
        let id = Id::try_from(format!("refused-{}", self.stand_ins.len() + 1))
            .expect("a stand-in is a name");
        self.stand_ins.push(id.clone());
        id
    }

    /// A name, or a stand-in for one that isn't allowed.
    pub fn id(&mut self, at: &str, text: &str, place: At) -> Id {
        Id::try_from(text.to_string()).unwrap_or_else(|problem| {
            self.mistake(at, problem, place);
            self.stand_in()
        })
    }

    pub fn path(&mut self, at: &str, text: &str, place: At) -> RelPath {
        RelPath::try_from(text.to_string()).unwrap_or_else(|problem| {
            self.mistake(at, problem, place);
            let stand_in = self.stand_in();
            RelPath::try_from(stand_in.to_string()).expect("a name is a path")
        })
    }

    /// The name of something new in `group`, such as `jobs`.
    pub fn declare(&mut self, group: &str, text: &str, place: At) -> Id {
        let mut id = self.id(group, text, place);
        if let Some(first) = self.places.get(&format!("{group}.{id}")) {
            let first = Place::from(*first);
            self.mistake(
                group,
                format!("'{id}' is already declared at {first}"),
                place,
            );
            id = self.stand_in();
        }
        self.places.insert(format!("{group}.{id}"), place);
        id
    }

    /// Has what was declared in one group count as declared in another.
    pub fn copy_places(&mut self, from: &str, to: &str) {
        let copied: Vec<_> = self
            .places
            .iter()
            .filter_map(|(at, place)| Some((format!("{to}{}", at.strip_prefix(from)?), *place)))
            .collect();
        self.places.extend(copied);
    }

    pub fn extension(
        &mut self,
        at: &str,
        backend: &str,
        settings: serde_json::Value,
        place: At,
    ) -> Option<(Id, serde_json::Map<String, serde_json::Value>)> {
        let id = self.id(at, backend, place);
        match settings {
            serde_json::Value::Object(map) => Some((id, map)),
            _ => {
                self.mistake(
                    at,
                    format!("the settings for '{backend}' must be an object"),
                    place,
                );
                None
            }
        }
    }
}

/// One pipeline, while it is being described.
///
/// Methods that declare something return a handle to it. Pass handles to
/// other jobs, and to functions that several pipelines share.
pub struct Pipeline {
    pub(crate) state: Shared,
}

impl Pipeline {
    pub(crate) fn new(name: &str, place: At) -> Self {
        Self {
            state: Rc::new(RefCell::new(State {
                name: name.into(),
                mistakes: Vec::new(),
                places: BTreeMap::from([(String::new(), place)]),
                stand_ins: Vec::new(),
                parameters: BTreeMap::new(),
                triggers: Vec::new(),
                sources: BTreeMap::new(),
                secrets: BTreeMap::new(),
                concurrency: None,
                jobs: BTreeMap::new(),
                extensions: BTreeMap::new(),
            })),
        }
    }

    /// Runs on a push to one of these branches.
    pub fn on_push<'a>(&self, branches: impl IntoIterator<Item = &'a str>) -> &Self {
        self.trigger(ir::Trigger::Push {
            branches: branches.into_iter().map(String::from).collect(),
        })
    }

    pub fn on_pull_request(&self) -> &Self {
        self.trigger(ir::Trigger::PullRequest {})
    }

    /// Runs when someone asks.
    pub fn on_request(&self) -> &Self {
        self.trigger(ir::Trigger::Manual {})
    }

    /// Runs by the clock, in UTC.
    pub fn on_schedule(&self, cron: &str) -> &Self {
        self.trigger(ir::Trigger::Schedule { cron: cron.into() })
    }

    fn trigger(&self, trigger: ir::Trigger) -> &Self {
        self.state.borrow_mut().triggers.push(trigger);
        self
    }

    /// Keeps runs from overlapping.
    pub fn concurrency(&self, concurrency: Concurrency) -> &Self {
        self.state.borrow_mut().concurrency = Some(concurrency.0);
        self
    }

    /// The revision that started the run.
    #[track_caller]
    pub fn source(&self, name: &str) -> Source {
        self.add_source(name, ir::Source::Triggering { keep_git: false })
    }

    /// Another repository, at one commit.
    #[track_caller]
    pub fn git_source(&self, name: &str, url: &str, commit: &str) -> Source {
        self.add_source(
            name,
            ir::Source::Git {
                url: url.into(),
                commit: commit.into(),
                keep_git: false,
            },
        )
    }

    #[track_caller]
    fn add_source(&self, name: &str, source: ir::Source) -> Source {
        let mut state = self.state.borrow_mut();
        let id = state.declare("sources", name, Location::caller());
        state.sources.insert(id.clone(), source);
        Source {
            owner: self.state.clone(),
            id,
        }
    }

    /// A secret jobs may be given. Only its name is ever written down.
    #[track_caller]
    pub fn secret(&self, name: &str, description: &str) -> Secret {
        let mut state = self.state.borrow_mut();
        let id = state.declare("secrets", name, Location::caller());
        let description = description.into();
        state.secrets.insert(id.clone(), ir::Secret { description });
        Secret {
            owner: self.state.clone(),
            id,
        }
    }

    /// Text given when a run is started. It must be, unless it has a
    /// [default](Param::default).
    #[track_caller]
    pub fn text_parameter(&self, name: &str, description: &str) -> Param<String> {
        self.parameter(
            name,
            ir::Parameter::String {
                description: description.into(),
                default: None,
                choices: None,
            },
        )
    }

    /// A whole number given when a run is started.
    #[track_caller]
    pub fn integer_parameter(&self, name: &str, description: &str) -> Param<i64> {
        self.parameter(
            name,
            ir::Parameter::Integer {
                description: description.into(),
                default: None,
                minimum: None,
                maximum: None,
            },
        )
    }

    /// A yes or no given when a run is started.
    #[track_caller]
    pub fn boolean_parameter(&self, name: &str, description: &str) -> Param<bool> {
        self.parameter(
            name,
            ir::Parameter::Boolean {
                description: description.into(),
                default: None,
            },
        )
    }

    #[track_caller]
    fn parameter<T: ParamType>(&self, name: &str, parameter: ir::Parameter) -> Param<T> {
        let mut state = self.state.borrow_mut();
        let id = state.declare("parameters", name, Location::caller());
        state.parameters.insert(id.clone(), parameter);
        Param {
            owner: self.state.clone(),
            id,
            holds: PhantomData,
        }
    }

    /// A job, and the least its machine must have.
    #[track_caller]
    pub fn job(&self, name: &str, machine: Machine) -> Job {
        let mut state = self.state.borrow_mut();
        let id = state.declare("jobs", name, Location::caller());
        state.jobs.insert(id.clone(), Draft::new(machine));
        Job {
            owner: self.state.clone(),
            id,
        }
    }

    /// Settings only one backend understands.
    #[track_caller]
    pub fn extension(&self, backend: &str, settings: serde_json::Value) -> &Self {
        let mut state = self.state.borrow_mut();
        let place = Location::caller();
        if let Some((id, map)) = state.extension("extensions", backend, settings, place) {
            state.extensions.insert(id, map);
        }
        self
    }

    pub(crate) fn finish(&self) -> Evaluated {
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        let name = state.name.clone();
        let here = state.places[""];
        let document = ir::Pipeline {
            ir_version: ir::IR_VERSION.into(),
            name: state.id("pipelines", &name, here),
            parameters: state.parameters.clone(),
            triggers: state.triggers.clone(),
            sources: state.sources.clone(),
            secrets: state.secrets.clone(),
            concurrency: state.concurrency.clone(),
            jobs: state
                .jobs
                .iter()
                .map(|(id, draft)| (id.clone(), draft.finish()))
                .collect(),
            extensions: state.extensions.clone(),
        };
        for problem in ir::validate(&document) {
            // A stand-in's own mistake has been reported.
            let text = problem.to_string();
            if state.stand_ins.iter().any(|id| text.contains(id.as_str())) {
                continue;
            }
            let place = state.places.get(&problem.at).copied().unwrap_or(here);
            state.mistake(&problem.at, problem.message, place);
        }
        let ok = state.mistakes.is_empty();
        Evaluated {
            name,
            document: ok.then(|| serde_json::to_value(&document).expect("the IR is JSON")),
            mistakes: state.mistakes.clone(),
        }
    }
}

/// Files a pipeline starts from.
#[derive(Clone)]
pub struct Source {
    pub(crate) owner: Shared,
    pub(crate) id: Id,
}

impl Source {
    /// Gives jobs the `.git` folder too.
    pub fn keep_git(self) -> Self {
        if let Some(ir::Source::Triggering { keep_git } | ir::Source::Git { keep_git, .. }) =
            self.owner.borrow_mut().sources.get_mut(&self.id)
        {
            *keep_git = true;
        }
        self
    }
}

/// A secret's name. It can only be given to a command's environment:
///
/// ```compile_fail
/// # use pipeline_api::*;
/// # fn f(p: &Pipeline, job: &Job) {
/// let token = p.secret("token", "");
/// job.when(branch().equals(&token));
/// # }
/// ```
#[derive(Clone)]
pub struct Secret {
    pub(crate) owner: Shared,
    pub(crate) id: Id,
}

/// Runs that mustn't overlap. One that has to wait keeps its place.
pub struct Concurrency(ir::Concurrency);

impl Concurrency {
    pub fn group(name: &str) -> Self {
        Self(ir::Concurrency {
            group: name.into(),
            per_branch: false,
            cancel_in_progress: false,
        })
    }

    /// Lets runs of different branches overlap.
    pub fn per_branch(mut self) -> Self {
        self.0.per_branch = true;
        self
    }

    /// A newer run stops the one before it.
    pub fn cancel_in_progress(mut self) -> Self {
        self.0.cancel_in_progress = true;
        self
    }
}
