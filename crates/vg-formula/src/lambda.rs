//! LET, LAMBDA and the lambda helper functions (MAP, REDUCE, SCAN, BYROW, BYCOL, MAKEARRAY,
//! ISOMITTED). These are special forms: their arguments are evaluated lazily with name bindings
//! in scope, so they live in the evaluator rather than in vg-fn.
use crate::eval::{Ev, R};
use crate::Expr;
use vg_core::{ErrorKind, Value};

/// One name bound by LET or a LAMBDA parameter.
#[derive(Clone, Debug)]
#[allow(dead_code)] // filled in by the LET/LAMBDA implementation
pub(crate) struct Binding {
    /// Upper-case name without the `_xlpm.` file prefix.
    pub name: String,
}

impl Ev<'_> {
    /// Value of a bare name: a LET/LAMBDA binding in scope, else #NAME? (defined names are not
    /// supported).
    pub(crate) fn name_value(&self, _name: &str, _sc: bool) -> R {
        R::V(Value::Error(ErrorKind::Name))
    }

    /// A call whose name is bound to a lambda in scope (`LET(f, LAMBDA(x, x+1), f(2))`); None
    /// when the name is not bound.
    pub(crate) fn call_bound(&self, _name: &str, _args: &[Expr], _sc: bool) -> Option<R> {
        None
    }

    /// LET, LAMBDA, MAP, REDUCE, SCAN, BYROW, BYCOL, MAKEARRAY, ISOMITTED.
    pub(crate) fn lambda_form(&self, _name: &str, _args: &[Expr], _sc: bool) -> R {
        R::V(Value::Error(ErrorKind::Name))
    }
}
