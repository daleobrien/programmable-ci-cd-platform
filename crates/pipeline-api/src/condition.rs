//! Parameters, and questions answered during a run.

use std::marker::PhantomData;
use std::ops::{Not, RangeInclusive};

use pipeline_ir as ir;
use pipeline_ir::Id;

use crate::pipeline::Shared;

/// What a parameter can hold.
pub trait ParamType: sealed::Sealed {}
impl ParamType for String {}
impl ParamType for i64 {}
impl ParamType for bool {}

mod sealed {
    pub trait Sealed {}
    impl Sealed for String {}
    impl Sealed for i64 {}
    impl Sealed for bool {}
}

/// A value given when a run is started. Its value isn't known yet: pass it to
/// a command's environment, or ask about it in [`Job::when`](crate::Job::when).
pub struct Param<T> {
    pub(crate) owner: Shared,
    pub(crate) id: Id,
    pub(crate) holds: PhantomData<T>,
}

impl<T> Clone for Param<T> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            id: self.id.clone(),
            holds: PhantomData,
        }
    }
}

impl<T> Param<T> {
    fn edit(self, change: impl FnOnce(&mut ir::Parameter)) -> Self {
        if let Some(parameter) = self.owner.borrow_mut().parameters.get_mut(&self.id) {
            change(parameter);
        }
        self
    }
}

impl Param<String> {
    pub fn default(self, value: &str) -> Self {
        self.edit(|p| {
            if let ir::Parameter::String { default, .. } = p {
                *default = Some(value.into());
            }
        })
    }

    /// Refuses any other text.
    pub fn choices<'a>(self, values: impl IntoIterator<Item = &'a str>) -> Self {
        self.edit(|p| {
            if let ir::Parameter::String { choices, .. } = p {
                *choices = Some(values.into_iter().map(String::from).collect());
            }
        })
    }
}

impl Param<i64> {
    pub fn default(self, value: i64) -> Self {
        self.edit(|p| {
            if let ir::Parameter::Integer { default, .. } = p {
                *default = Some(value);
            }
        })
    }

    pub fn range(self, range: RangeInclusive<i64>) -> Self {
        self.edit(|p| {
            if let ir::Parameter::Integer {
                minimum, maximum, ..
            } = p
            {
                (*minimum, *maximum) = (Some(*range.start()), Some(*range.end()));
            }
        })
    }
}

impl Param<bool> {
    pub fn default(self, value: bool) -> Self {
        self.edit(|p| {
            if let ir::Parameter::Boolean { default, .. } = p {
                *default = Some(value);
            }
        })
    }
}

/// What started a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Push,
    PullRequest,
    Request,
    Schedule,
}

pub struct EventContext;
pub struct BranchContext;

/// What started the run, to compare with an [`Event`].
pub fn event() -> EventContext {
    EventContext
}

/// The run's branch, to compare with a name. It is empty for pull requests,
/// so a fork's branch called `main` isn't taken for yours.
pub fn branch() -> BranchContext {
    BranchContext
}

/// What an [`Operand`] comes to.
#[doc(hidden)]
pub struct Side {
    ir: ir::Operand,
    owner: Option<Shared>,
}

/// One side of a comparison. Both sides must hold the same type:
///
/// ```compile_fail
/// # use pipeline_api::*;
/// # fn f(p: &Pipeline, job: &Job) {
/// let count = p.integer_parameter("count", "");
/// job.when(count.equals("four"));
/// # }
/// ```
pub trait Operand: Sized {
    type Holds;

    #[doc(hidden)]
    fn operand(&self) -> Side;

    fn equals(&self, other: impl Operand<Holds = Self::Holds>) -> Condition {
        let (a, b) = (self.operand(), other.operand());
        Condition {
            ir: ir::Condition::Equal([a.ir, b.ir]),
            owners: a.owner.into_iter().chain(b.owner).collect(),
        }
    }
}

macro_rules! operand {
    ($($type:ty, $holds:ty, |$value:ident| $operand:expr;)*) => {$(
        impl Operand for $type {
            type Holds = $holds;
            fn operand(&self) -> Side {
                let $value = self;
                Side { ir: $operand, owner: None }
            }
        }
    )*};
}

operand! {
    &str, String, |v| ir::Operand::Literal(ir::Scalar::String(v.to_string()));
    i64, i64, |v| ir::Operand::Literal(ir::Scalar::Integer(*v));
    bool, bool, |v| ir::Operand::Literal(ir::Scalar::Boolean(*v));
    BranchContext, String, |_v| ir::Operand::Context(ir::ConditionContext::Branch);
    EventContext, Event, |_v| ir::Operand::Context(ir::ConditionContext::Event);
    Event, Event, |v| ir::Operand::Literal(ir::Scalar::String(match v {
        Event::Push => "push",
        Event::PullRequest => "pull_request",
        Event::Request => "manual",
        Event::Schedule => "schedule",
    }.into()));
}

impl<T: ParamType> Operand for Param<T> {
    type Holds = T;
    fn operand(&self) -> Side {
        Side {
            ir: ir::Operand::Param(self.id.clone()),
            owner: Some(self.owner.clone()),
        }
    }
}

impl<T: Operand> Operand for &T {
    type Holds = T::Holds;
    fn operand(&self) -> Side {
        T::operand(self)
    }
}

/// A question answered when a job could run. Make one with
/// [`Operand::equals`], and combine them with [`and`](Self::and),
/// [`or`](Self::or) and `!`.
#[derive(Clone)]
pub struct Condition {
    pub(crate) ir: ir::Condition,
    pub(crate) owners: Vec<Shared>,
}

impl Condition {
    pub fn and(self, other: Condition) -> Condition {
        let both = |a, b| match a {
            ir::Condition::All(mut inner) => {
                inner.push(b);
                ir::Condition::All(inner)
            }
            a => ir::Condition::All(vec![a, b]),
        };
        self.join(other, both)
    }

    pub fn or(self, other: Condition) -> Condition {
        let either = |a, b| match a {
            ir::Condition::Any(mut inner) => {
                inner.push(b);
                ir::Condition::Any(inner)
            }
            a => ir::Condition::Any(vec![a, b]),
        };
        self.join(other, either)
    }

    fn join(
        mut self,
        other: Condition,
        how: impl FnOnce(ir::Condition, ir::Condition) -> ir::Condition,
    ) -> Condition {
        self.owners.extend(other.owners);
        Condition {
            ir: how(self.ir, other.ir),
            owners: self.owners,
        }
    }
}

impl Not for Condition {
    type Output = Condition;
    fn not(self) -> Condition {
        Condition {
            ir: ir::Condition::Not(Box::new(self.ir)),
            owners: self.owners,
        }
    }
}
