//! League formulas in CEL. A formula fills one hook of the scoring pipeline and sees only that
//! hook's variables; Fantasma adds `sum()` on lists and `goals(total, threshold, step)`, and
//! refuses loops over maps, whose order changes from one evaluation to the next.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock};

use cel::common::ast::{
    CallExpr, EntryExpr, Expr, ListExpr, LiteralValue, MapExpr, StructExpr, operators,
};
use cel::common::types::{
    CelBytes, CelInt, CelList, CelMap, CelOptional, CelString, DYN_TYPE, INT_TYPE, Kind,
};
use cel::common::value::{CowVal, Val};
use cel::objects::{Key, Map};
use cel::parser::Expression;
use cel::{Context, Env, ExecutionError, RuntimeOptions, Value};

/// Longer formulas are refused before parsing.
pub const MAX_SOURCE: usize = 4096;
/// Stack for compiling a formula; only touched as deep as the formula nests.
const COMPILE_STACK: usize = 64 * 1024 * 1024;
/// Comprehension iterations one evaluation may run, across every `map`, `filter` and `all`.
/// Saving rules evaluates `team_score` two dozen times, so this bounds that too.
pub const MAX_ITERATIONS: u64 = 1_000;
/// Work one evaluation may do: every variable read and every `+` counts the size of its value,
/// every loop the size of its body for each item. An iteration of a realistic formula takes about
/// 25, and reading the whole team in it 56 more.
pub const MAX_WORK: usize = 100_000;
/// The function every loop passes its range through. No formula can spell the name.
const LOOP_RANGE: &str = "@loop_range";
/// The function every variable read and every `+` passes its value through.
const COUNTED: &str = "@counted";

/// Where a formula plugs into scoring, and so what it can see and must return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hook {
    /// One player's fantavoto from their match. Clients evaluate it; Fantasma never holds the
    /// inputs, which come from licensed data.
    Fantavoto,
    /// A team's total from the players who count after substitutions.
    TeamScore,
    /// A head-to-head result from the two totals: goals for each side.
    MatchResult,
}

impl Hook {
    /// The variables a formula of this hook may use.
    #[must_use]
    pub fn variables(self) -> &'static [&'static str] {
        match self {
            Self::Fantavoto => &[
                "vote",
                "goals",
                "assists",
                "penalties_scored",
                "penalties_missed",
                "penalties_saved",
                "own_goals",
                "yellow_cards",
                "red_cards",
                "goals_conceded",
                "clean_sheet",
                "role",
            ],
            Self::TeamScore => &["players", "home"],
            Self::MatchResult => &["home_total", "away_total"],
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Fantavoto => "fantavoto",
            Self::TeamScore => "team_score",
            Self::MatchResult => "match_result",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormulaError {
    TooLong,
    /// Postgres text cannot hold one.
    Nul,
    Syntax(String),
    UnknownVariable(String),
    /// Evaluation failed, or returned something other than what the hook needs.
    Evaluation(String),
    /// The machine could not compile now; the formula may be fine.
    Unavailable(String),
}

impl fmt::Display for FormulaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(f, "longer than {MAX_SOURCE} bytes"),
            Self::Nul => write!(f, "must not contain NUL characters"),
            Self::Syntax(error) => write!(f, "does not parse: {error}"),
            Self::UnknownVariable(name) => {
                write!(f, "uses `{name}`, which this formula cannot see")
            }
            Self::Evaluation(error) => write!(f, "{error}"),
            Self::Unavailable(error) => write!(f, "cannot compile now: {error}"),
        }
    }
}

impl std::error::Error for FormulaError {}

/// A player who counts for their team, as `team_score` sees them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counted {
    pub role: crate::Role,
    pub fantavoto: i64,
}

/// One player's match, as `fantavoto` sees it. Fantasma only builds this to check a formula on
/// sample values; clients fill it from their own data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Performance {
    pub vote: i64,
    pub goals: i64,
    pub assists: i64,
    pub penalties_scored: i64,
    pub penalties_missed: i64,
    pub penalties_saved: i64,
    pub own_goals: i64,
    pub yellow_cards: i64,
    pub red_cards: i64,
    pub goals_conceded: i64,
    pub clean_sheet: bool,
    pub role: Option<crate::Role>,
}

static ENV: LazyLock<Arc<Env>> = LazyLock::new(|| {
    let mut env = Env::stdlib();
    env.set_options(RuntimeOptions::default().with_max_iterations(MAX_ITERATIONS));
    env.add_overload(LOOP_RANGE, LOOP_RANGE, vec![DYN_TYPE, INT_TYPE], loop_range)
        .expect("the name is Fantasma's own");
    env.add_overload(COUNTED, COUNTED, vec![DYN_TYPE], counted)
        .expect("the name is Fantasma's own");
    Arc::new(env)
});

thread_local! {
    /// The work of the evaluation running on this thread.
    static WORK: Cell<usize> = const { Cell::new(0) };
}

/// Adds to the work of this evaluation. Once it is over [`MAX_WORK`] every later call fails too.
fn spend(work: usize) -> Result<(), ExecutionError> {
    WORK.set(WORK.get().saturating_add(work));
    if WORK.get() > MAX_WORK {
        return Err(ExecutionError::function_error("work", "too much"));
    }
    Ok(())
}

/// Refuses a map, and pays for running a body of `args[1]` operations on each item of the range.
fn loop_range<'b, 'v>(mut args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let range = args.remove(0);
    if range.get_type().kind() == Kind::Map {
        return Err(ExecutionError::function_error(
            "loop",
            "cannot loop over a map, only over a list",
        ));
    }
    if let (Some(items), Some(body)) = (
        range.downcast_ref::<CelList>(),
        args[0].downcast_ref::<CelInt>(),
    ) {
        let body = usize::try_from(*body.inner()).unwrap_or(usize::MAX);
        spend(items.inner().len().saturating_mul(body))?;
    }
    Ok(range)
}

fn counted<'b, 'v>(mut args: Vec<CowVal<'b, 'v>>) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let value = args.remove(0);
    spend(size(value.as_ref()))?;
    Ok(value)
}

/// What copying `value` takes: one for each value in it, and one more for every 16 bytes of text.
fn size(value: &dyn Val) -> usize {
    let inside = if let Some(list) = value.downcast_ref::<CelList>() {
        list.inner().iter().map(|item| size(item.as_ref())).sum()
    } else if let Some(map) = value.downcast_ref::<CelMap>() {
        let entries = map.inner().iter();
        entries
            .map(|(key, value)| size(key.inner()) + size(value.as_ref()))
            .sum()
    } else if let Some(optional) = value.downcast_ref::<CelOptional>() {
        optional.option().map_or(0, size)
    } else if let Some(text) = value.downcast_ref::<CelString>() {
        text.inner().len() / 16
    } else if let Some(bytes) = value.downcast_ref::<CelBytes>() {
        bytes.inner().len() / 16
    } else {
        0
    };
    1 + inside
}

/// Replaces `expression` with a call to `function` on it and `more`.
fn pass_through(function: &str, expression: &mut Expression, more: Option<Expression>) {
    let id = expression.id;
    let mut args = vec![std::mem::take(expression)];
    args.extend(more);
    *expression = Expression {
        id,
        expr: Expr::Call(CallExpr {
            func_name: function.to_owned(),
            target: None,
            args,
        }),
    };
}

/// Passes the range of every loop in `expression` through [`loop_range`], and every variable read
/// and every `+` through [`counted`]. Returns how many operations `expression` holds, those of a
/// loop's body once.
fn guard(expression: &mut Expression) -> usize {
    // Names with an `@` are what loops build up. cel appends to them in place, which costs nothing
    // to count and only works while the `+` stays as `map` and `filter` write it.
    let built = |part: &Expr| matches!(part, Expr::Ident(name) if name.starts_with('@'));
    let copies = match &expression.expr {
        Expr::Call(call) => call.func_name == operators::ADD && !built(&call.args[0].expr),
        part @ Expr::Ident(_) => !built(part),
        _ => false,
    };
    let inside = match &mut expression.expr {
        Expr::Comprehension(each) => {
            let body = guard(&mut each.loop_cond) + guard(&mut each.loop_step);
            let around =
                guard(&mut each.iter_range) + guard(&mut each.accu_init) + guard(&mut each.result);
            let operations = i64::try_from(body).unwrap_or(i64::MAX);
            let operations = Expression {
                id: each.iter_range.id,
                expr: Expr::Literal(LiteralValue::Int(operations.into())),
            };
            pass_through(LOOP_RANGE, &mut each.iter_range, Some(operations));
            body + around
        }
        Expr::Call(call) => {
            let target = call.target.as_deref_mut().into_iter();
            target.chain(&mut call.args).map(guard).sum()
        }
        Expr::List(ListExpr { elements, .. }) => elements.iter_mut().map(guard).sum(),
        Expr::Map(MapExpr { entries }) | Expr::Struct(StructExpr { entries, .. }) => entries
            .iter_mut()
            .map(|entry| match &mut entry.expr {
                EntryExpr::MapEntry(entry) => guard(&mut entry.key) + guard(&mut entry.value),
                EntryExpr::StructField(field) => guard(&mut field.value),
            })
            .sum(),
        Expr::Select(select) => guard(&mut select.operand),
        Expr::Unspecified | Expr::Ident(_) | Expr::Literal(_) => 0,
    };
    if copies {
        pass_through(COUNTED, expression, None);
    }
    1 + inside
}

/// `error` as text, cut where the first map opens: cel prints the values an operation failed on,
/// and a map's entries in an order that changes from one evaluation to the next.
fn reason(error: &ExecutionError) -> String {
    let mut text = error.to_string();
    if let Some((before, _)) = text.split_once("Map(") {
        text = format!("{before}Map(…");
    }
    text
}

/// The goals a total is worth: none under `threshold`, then one more every `step`.
fn goals(total: i64, threshold: i64, step: i64) -> Result<i64, ExecutionError> {
    if step <= 0 {
        return Err(ExecutionError::function_error(
            "goals",
            "step must be positive",
        ));
    }
    Ok(if total < threshold {
        0
    } else {
        (total - threshold) / step + 1
    })
}

fn sum(
    cel::extractors::This(items): cel::extractors::This<Arc<Vec<Value>>>,
) -> Result<i64, ExecutionError> {
    items.iter().try_fold(0_i64, |total, item| match item {
        Value::Int(n) => total
            .checked_add(*n)
            .ok_or_else(|| ExecutionError::function_error("sum", "overflow")),
        other => Err(ExecutionError::function_error(
            "sum",
            format!("sums integers, not {:?}", other.type_of()),
        )),
    })
}

/// A root context with Fantasma's functions; evaluations bind their variables in a child scope.
fn root() -> Context<'static, 'static> {
    let mut context = Context::with_env(Arc::clone(&ENV));
    context
        .add_function("goals", goals)
        .expect("goals is not a standard function");
    context
        .add_function("sum", sum)
        .expect("sum is not a standard function");
    context
}

/// A compiled formula, checked to use only its hook's variables.
#[derive(Debug)]
pub struct Formula {
    hook: Hook,
    expression: Expression,
}

impl Formula {
    /// Compiles and checks `source` on a thread of its own: cel's parser recurses once per level
    /// of nesting, up to 96, and unoptimized builds need far more stack per level than the
    /// 2 MiB an async worker has. Saving rules is rare enough for a thread each time.
    pub fn compile(hook: Hook, source: &str) -> Result<Self, FormulaError> {
        if source.len() > MAX_SOURCE {
            return Err(FormulaError::TooLong);
        }
        if source.contains('\0') {
            return Err(FormulaError::Nul);
        }
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("formula".into())
                .stack_size(COMPILE_STACK)
                .spawn_scoped(scope, || Self::compile_here(hook, source))
                .map_err(|error| FormulaError::Unavailable(error.to_string()))?
                .join()
                .unwrap_or_else(|_| Err(FormulaError::Evaluation("the compiler failed".into())))
        })
    }

    fn compile_here(hook: Hook, source: &str) -> Result<Self, FormulaError> {
        let mut expression = ENV
            .parser()
            .parse(source)
            .map_err(|error| FormulaError::Syntax(error.to_string()))?;
        if let Some(unknown) = expression
            .references()
            .variables()
            .into_iter()
            .find(|name| !hook.variables().contains(name))
        {
            return Err(FormulaError::UnknownVariable(unknown.to_owned()));
        }
        guard(&mut expression);
        let formula = Self { hook, expression };
        formula.check()?;
        Ok(formula)
    }

    #[must_use]
    pub fn hook(&self) -> Hook {
        self.hook
    }

    /// Evaluates on sample inputs, so a formula that cannot produce the hook's result is refused
    /// when the rules are saved rather than when a matchday is scored.
    fn check(&self) -> Result<(), FormulaError> {
        match self.hook {
            Hook::Fantavoto => self
                .fantavoto(&Performance {
                    vote: 600,
                    role: Some(crate::Role::Midfielder),
                    ..Performance::default()
                })
                .map(drop),
            Hook::TeamScore => self.check_team_score(),
            Hook::MatchResult => self.match_result(6600, 6600).map(drop),
        }
    }

    /// Tries every number of players a team can be left with, from a 4-4-2 down to nobody.
    fn check_team_score(&self) -> Result<(), FormulaError> {
        use crate::Role::{Defender as D, Forward as F, Goalkeeper as G, Midfielder as M};
        let eleven = [G, D, D, D, D, M, M, M, M, F, F].map(|role| Counted {
            role,
            fantavoto: 600,
        });
        for count in (0..=eleven.len()).rev() {
            for home in [true, false] {
                self.team_score(&eleven[..count], home).map_err(|error| {
                    FormulaError::Evaluation(format!(
                        "with {count} players and `home` = {home}: {error}"
                    ))
                })?;
            }
        }
        Ok(())
    }

    fn run(&self, bind: impl FnOnce(&mut Context<'_, 'static>)) -> Result<Value, FormulaError> {
        thread_local! {
            static ROOT: Context<'static, 'static> = root();
        }
        ROOT.with(|root| {
            let mut scope = root.new_inner_scope();
            bind(&mut scope);
            WORK.set(0);
            let result = Value::resolve(&self.expression, &scope);
            // `||` and `&&` can drop the error that said so.
            if WORK.get() > MAX_WORK {
                return Err(FormulaError::Evaluation(format!(
                    "takes more work than one evaluation may do ({MAX_WORK})"
                )));
            }
            result.map_err(|error| FormulaError::Evaluation(reason(&error)))
        })
    }

    fn integer(&self, value: Value) -> Result<i64, FormulaError> {
        match value {
            Value::Int(n) => Ok(n),
            other => Err(FormulaError::Evaluation(format!(
                "{} must return an integer, not {:?}",
                self.hook.name(),
                other.type_of()
            ))),
        }
    }

    pub fn fantavoto(&self, performance: &Performance) -> Result<i64, FormulaError> {
        debug_assert_eq!(self.hook, Hook::Fantavoto);
        let value = self.run(|scope| {
            let p = performance;
            for (name, value) in [
                ("vote", p.vote),
                ("goals", p.goals),
                ("assists", p.assists),
                ("penalties_scored", p.penalties_scored),
                ("penalties_missed", p.penalties_missed),
                ("penalties_saved", p.penalties_saved),
                ("own_goals", p.own_goals),
                ("yellow_cards", p.yellow_cards),
                ("red_cards", p.red_cards),
                ("goals_conceded", p.goals_conceded),
            ] {
                scope.add_variable_from_value(name, value);
            }
            scope.add_variable_from_value("clean_sheet", p.clean_sheet);
            scope.add_variable_from_value("role", p.role.map_or("", crate::Role::name));
        })?;
        self.integer(value)
    }

    /// The team's total from `players`, those who count: eleven at most, fewer when nobody on
    /// the bench covers an absent starter.
    pub fn team_score(&self, players: &[Counted], home: bool) -> Result<i64, FormulaError> {
        debug_assert_eq!(self.hook, Hook::TeamScore);
        let players: Vec<Value> = players
            .iter()
            .map(|player| {
                let fields: HashMap<Key, Value> = [
                    (Key::from("role"), Value::from(player.role.name())),
                    (Key::from("fantavoto"), Value::Int(player.fantavoto)),
                ]
                .into();
                Value::Map(Map::from(fields))
            })
            .collect();
        let value = self.run(|scope| {
            scope.add_variable_from_value("players", players);
            scope.add_variable_from_value("home", home);
        })?;
        self.integer(value)
    }

    /// Goals for the home and away side from the two totals.
    pub fn match_result(
        &self,
        home_total: i64,
        away_total: i64,
    ) -> Result<(i64, i64), FormulaError> {
        debug_assert_eq!(self.hook, Hook::MatchResult);
        let value = self.run(|scope| {
            scope.add_variable_from_value("home_total", home_total);
            scope.add_variable_from_value("away_total", away_total);
        })?;
        let wrong = || {
            FormulaError::Evaluation(
                "match_result must return {'home': int, 'away': int}".to_owned(),
            )
        };
        let Value::Map(result) = value else {
            return Err(wrong());
        };
        let side = |name: &str| match result.get(&Key::from(name)) {
            Some(Value::Int(goals)) if *goals >= 0 => Ok(*goals),
            _ => Err(wrong()),
        };
        Ok((side("home")?, side("away")?))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::Role;

    fn eleven(fantavoto: i64) -> Vec<Counted> {
        vec![
            Counted {
                role: Role::Defender,
                fantavoto,
            };
            11
        ]
    }

    #[test]
    fn team_score_sums_the_eleven() {
        let formula = Formula::compile(
            Hook::TeamScore,
            "players.map(p, p.fantavoto).sum() + (home ? 100 : 0)",
        )
        .expect("compile");
        assert_eq!(formula.team_score(&eleven(650), true), Ok(7250));
        assert_eq!(formula.team_score(&eleven(650), false), Ok(7150));
    }

    #[test]
    fn match_result_counts_goals_by_threshold() {
        let formula = Formula::compile(
            Hook::MatchResult,
            "{'home': goals(home_total, 6600, 600), 'away': goals(away_total, 6600, 600)}",
        )
        .expect("compile");
        assert_eq!(formula.match_result(6550, 6600), Ok((0, 1)));
        assert_eq!(formula.match_result(7800, 7199), Ok((3, 1)));
        assert_eq!(formula.match_result(7200, 6599), Ok((2, 0)));
    }

    #[test]
    fn fantavoto_sees_the_match() {
        let formula = Formula::compile(
            Hook::Fantavoto,
            "vote + goals * 300 - yellow_cards * 50 + (clean_sheet && role == 'goalkeeper' ? 100 : 0)",
        )
        .expect("compile");
        let performance = Performance {
            vote: 650,
            goals: 1,
            yellow_cards: 1,
            clean_sheet: true,
            role: Some(Role::Goalkeeper),
            ..Performance::default()
        };
        assert_eq!(formula.fantavoto(&performance), Ok(1000));
    }

    #[test]
    fn formulas_see_only_their_hook() {
        assert_eq!(
            Formula::compile(Hook::TeamScore, "players.size() + goals").err(),
            Some(FormulaError::UnknownVariable("goals".into()))
        );
        assert_eq!(
            Formula::compile(Hook::MatchResult, "{'home': secret, 'away': 0}").err(),
            Some(FormulaError::UnknownVariable("secret".into()))
        );
    }

    #[test]
    fn refuses_what_cannot_be_a_result() {
        for (hook, source) in [
            (Hook::TeamScore, "'many points'"),
            (Hook::TeamScore, "players.map(p, p.role).sum()"),
            (Hook::TeamScore, "players.map(p, p.vote).sum()"),
            (Hook::TeamScore, "66.0"),
            (Hook::MatchResult, "{'home': 1}"),
            (Hook::MatchResult, "{'home': -1, 'away': 0}"),
            (
                Hook::MatchResult,
                "{'home': goals(home_total, 6600, 0), 'away': 0}",
            ),
            (Hook::Fantavoto, "vote / 0"),
        ] {
            assert!(
                matches!(
                    Formula::compile(hook, source),
                    Err(FormulaError::Evaluation(_))
                ),
                "{source}"
            );
        }
        assert!(matches!(
            Formula::compile(Hook::TeamScore, "players.map("),
            Err(FormulaError::Syntax(_))
        ));
    }

    #[test]
    fn team_score_is_tried_on_every_number_of_players_a_team_can_be_left_with() {
        for (source, failure) in [
            (
                "players.map(p, p.fantavoto).sum() / players.size()",
                "with 0 players and `home` = true: Division by zero",
            ),
            (
                "players[10].fantavoto",
                "with 10 players and `home` = true: ",
            ),
            (
                "players.filter(p, p.role == 'forward')[0].fantavoto",
                "with 9 players and `home` = true: ",
            ),
            ("1 / players.size()", "with 0 players and `home` = true: "),
            (
                "home ? 0 : 1 / players.size()",
                "with 0 players and `home` = false: ",
            ),
            (
                "players.map(p, p.vote).sum()",
                "with 11 players and `home` = true: ",
            ),
        ] {
            let error = Formula::compile(Hook::TeamScore, source)
                .expect_err(source)
                .to_string();
            assert!(error.starts_with(failure), "{source}: {error}");
        }
        for source in [
            "players.map(p, p.fantavoto).sum()",
            "players.size() == 0 ? 0 : players.map(p, p.fantavoto).sum() / players.size() * 11",
        ] {
            assert!(
                Formula::compile(Hook::TeamScore, source).is_ok(),
                "{source}"
            );
        }
    }

    #[test]
    fn a_defence_modifier_written_the_long_way_is_within_the_bounds() {
        let defenders = "players.filter(p, p.role == 'defender')";
        let best_three = format!(
            "{defenders}.filter(d, {defenders}.filter(e, e.fantavoto > d.fantavoto).size() < 3)\
             .map(d, d.fantavoto).sum() / 3"
        );
        let tiers = [(700, 600), (675, 500), (650, 300), (625, 200), (600, 100)]
            .map(|(average, bonus)| format!("{best_three} >= {average} ? {bonus} : "))
            .concat();
        let formula = Formula::compile(
            Hook::TeamScore,
            &format!("players.map(p, p.fantavoto).sum() + ({defenders}.size() < 4 ? 0 : {tiers}0)"),
        )
        .expect("compile");
        let back_five: Vec<Counted> = [700, 680, 650, 550, 500]
            .map(|fantavoto| Counted {
                role: Role::Defender,
                fantavoto,
            })
            .to_vec();
        assert_eq!(formula.team_score(&back_five, false), Ok(3080 + 500));
        assert_eq!(formula.team_score(&back_five[..3], false), Ok(2030));
        assert!(formula.team_score(&eleven(500), false).is_ok());
    }

    #[test]
    fn hostile_formulas_are_bounded() {
        assert_eq!(
            Formula::compile(Hook::TeamScore, &"1".repeat(MAX_SOURCE + 1)).err(),
            Some(FormulaError::TooLong)
        );
        let nested = format!("{}1{}", "(".repeat(500), ")".repeat(500));
        assert!(matches!(
            Formula::compile(Hook::TeamScore, &nested),
            Err(FormulaError::Syntax(_))
        ));
        let hundred = format!("[{}]", vec!["0"; 100].join(","));
        let explosive = format!("{hundred}.map(a, {hundred}.map(b, {hundred}.map(c, a))).size()");
        assert!(matches!(
            Formula::compile(Hook::TeamScore, &explosive),
            Err(FormulaError::Evaluation(_))
        ));
    }

    #[test]
    fn a_formula_that_copies_too_much_is_refused() {
        // Each step doubles the value before it, so 18 of them make 262,144 copies.
        let doubled = |first: &str, twice: &str| {
            let chain = format!(".map(v, {twice})").repeat(18);
            format!("[{first}]{chain}.size()")
        };
        let nested = |twice: &str| {
            let deep = format!("[{twice}].map(v, ").repeat(18);
            format!("[1].map(v, {deep}v{}).size()", ")".repeat(18))
        };
        let zeros = |many| format!("[{}]", vec!["0"; many].join(","));
        let loops = |body: &str| format!("{0}.map(x, {0}.map(y, {body})).size()", zeros(31));
        let sources = [
            doubled("[1]", "[v, v]"),
            doubled("[1]", "v + v"),
            doubled("'0123456789abcdef'", "v + v"),
            doubled("b'0123456789abcdef'", "v + v"),
            doubled("1", "{'a': v, 'b': v}"),
            doubled(
                "1",
                "[v, v][?0].hasValue() ? {'a': [v, v]}[?'a'] : {'a': v}[?'a']",
            ),
            nested("[v, v]"),
            loops(&zeros(1000)),
            format!(
                "{}.map(x, {}{}).size()",
                zeros(50),
                zeros(1000),
                " + []".repeat(80)
            ),
            format!("{} > 0 || true ? 1 : 0", doubled("[1]", "[v, v]")),
        ];
        for source in sources {
            let error = Formula::compile(Hook::Fantavoto, &source)
                .expect_err(&source)
                .to_string();
            assert!(error.contains("more work"), "{source}: {error}");
        }
    }

    #[test]
    fn a_formula_may_use_every_iteration_it_is_allowed() {
        let zeros = |many| format!("[{}]", vec!["0"; many].join(","));
        let team = "players.size()";
        for (source, expected) in [
            (
                format!("{0}.map(x, {0}.map(y, {team}).sum()).sum()", zeros(31)),
                31 * 31 * 11,
            ),
            (format!("{}.map(x, x).size()", zeros(990)), 990),
        ] {
            assert_eq!(evaluate(Hook::TeamScore, &source), Ok(expected));
        }
    }

    /// Compiles `source` and evaluates it on the values its hook is checked with.
    fn evaluate(hook: Hook, source: &str) -> Result<i64, FormulaError> {
        let formula = Formula::compile(hook, source)?;
        match hook {
            Hook::Fantavoto => formula.fantavoto(&Performance {
                vote: 600,
                role: Some(Role::Midfielder),
                ..Performance::default()
            }),
            Hook::TeamScore => formula.team_score(&eleven(600), true),
            Hook::MatchResult => formula.match_result(6600, 6600).map(|(home, _)| home),
        }
    }

    #[test]
    fn the_order_of_a_map_never_reaches_a_result() {
        for (hook, source) in [
            (
                Hook::TeamScore,
                "players.size() == 0 ? 0 : players[0].map(key, key == 'role' ? 1 : 2)[0]",
            ),
            (
                Hook::Fantavoto,
                "{'a': 1, 'b': 2}.filter(key, true)[0] == 'a' ? 1 : 2",
            ),
            (
                Hook::MatchResult,
                "{'home': {'a': 1, 'b': 2}.map(key, true, key == 'a' ? 1 : 2)[0], 'away': 0}",
            ),
            (Hook::Fantavoto, "vote + {'a': 1, 'b': 2}"),
            (Hook::Fantavoto, "goals({'a': 1, 'b': 2}, 1, 1)"),
        ] {
            let outcomes: BTreeSet<String> = (0..64)
                .map(|_| format!("{:?}", evaluate(hook, source)))
                .collect();
            assert_eq!(outcomes.len(), 1, "{source}: {outcomes:?}");
        }
    }

    #[test]
    fn a_loop_over_a_map_is_refused() {
        let loops = [
            "RANGE.all(key, true) ? 1 : 0",
            "RANGE.exists(key, true) ? 1 : 0",
            "RANGE.exists_one(key, true) ? 1 : 0",
            "RANGE.existsOne(key, true) ? 1 : 0",
            "RANGE.map(key, 1).size()",
            "RANGE.map(key, true, 1).size()",
            "RANGE.filter(key, true).size()",
        ];
        let anywhere = [
            "LOOP",
            "[LOOP].size()",
            "[1].map(n, LOOP)[0]",
            "[1].filter(n, LOOP == n).size()",
            "[LOOP].map(n, n)[0]",
            "{'a': LOOP}.a",
            "{LOOP: 1}.size()",
            "goals(LOOP, 1, 1)",
            "(LOOP) > 0 ? 1 : 0",
            "{'a': 1}[?string(LOOP)].hasValue() ? 1 : 0",
            "{'m': 1}.?m.optMap(n, LOOP).value()",
            "{'m': {'n': 1}}.?m.optFlatMap(n, {'a': LOOP}.?a).value()",
        ];
        let written = "{'a': 1, 'b': 2}";
        let built = "[1].map(n, {'a': n, 'b': n})[0]";
        for (hook, ranges) in [
            (Hook::Fantavoto, &[written, built][..]),
            (Hook::TeamScore, &["players[0]", written, built]),
            (Hook::MatchResult, &[written, built]),
        ] {
            for range in ranges {
                for place in anywhere {
                    for each in loops {
                        let mut source = place.replace("LOOP", &each.replace("RANGE", range));
                        if hook == Hook::MatchResult {
                            source = format!("{{'home': {source}, 'away': 0}}");
                        }
                        let error = Formula::compile(hook, &source)
                            .expect_err(&source)
                            .to_string();
                        assert!(
                            error.contains("cannot loop over a map"),
                            "{source}: {error}"
                        );
                    }
                }
            }
        }
        for source in [
            "{'a': 1}.all(key, value, true) ? 1 : 0",
            "{'a': 1}.exists(key, value, true) ? 1 : 0",
            "{'a': 1}.exists_one(key, value, true) ? 1 : 0",
            "{'a': 1}.transformList(key, value, 1).size()",
            "{'a': 1}.transformMap(key, value, 1).size()",
        ] {
            assert!(
                Formula::compile(Hook::Fantavoto, source).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn maps_can_be_read_measured_and_compared() {
        for (hook, source, expected) in [
            (
                Hook::TeamScore,
                "players.map(p, p.fantavoto + p['fantavoto']).sum()",
                13200,
            ),
            (
                Hook::TeamScore,
                "players.filter(p, 'role' in p && !('vote' in p)).size()",
                11,
            ),
            (
                Hook::TeamScore,
                "players.filter(p, has(p.role) && !has(p.vote)).size()",
                11,
            ),
            (
                Hook::TeamScore,
                "players.map(p, p.size() + size(p)).sum()",
                44,
            ),
            (
                Hook::TeamScore,
                "players.filter(p, p == {'fantavoto': 600, 'role': 'defender'}).size()",
                11,
            ),
            (
                Hook::TeamScore,
                "players.map(p, {'defender': 3}[?p.role].orValue(1)).sum()",
                33,
            ),
            (Hook::Fantavoto, "{'midfielder': vote}[role]", 600),
            (
                Hook::MatchResult,
                "{'home': {'a': 1, 'b': 2} == {'b': 2, 'a': 1} ? 1 : 0, 'away': 0}",
                1,
            ),
        ] {
            assert_eq!(evaluate(hook, source), Ok(expected), "{source}");
        }
    }
}
