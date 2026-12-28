//! Runs written down, found again, counted over days and forgotten.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use kit_ai_agent::{ActionRecord, AgentUsage};
use kit_db::sqlx::pool::PoolConnection;
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection, Postgres};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_ai_runs::core::RunCatalog;
use mod_ai_runs::{
    AiRuns, KEEP_DAYS, MAX_ACTIONS, MAX_INPUT_BYTES, MAX_PAGE, MIGRATIONS, ModelRow, NewRun,
    PassedOver, ROUTE_TOOL, Range, ReportQuery, ReportSection, RunError, RunFilter, RunReport,
    TaskRow,
};
use serde_json::{Value, json};

const BIG: &str = "acme/large";
const SMALL: &str = "acme/small";

struct World {
    test: TestDb,
    runs: AiRuns,
    scope: ScopeId,
}

impl World {
    async fn new() -> Self {
        let catalog = RunCatalog::new(&["reply", "digest"], &["replied", "digested", "skipped"])
            .failed("error")
            .handed_over("handoff");
        Self {
            test: TestDb::new(&[&MIGRATIONS]).await,
            runs: AiRuns::new(catalog),
            scope: ScopeId::from_uuid(new_id()),
        }
    }

    async fn conn(&self) -> PoolConnection<Postgres> {
        self.test.db().pool().acquire().await.unwrap()
    }

    async fn add(&self, run: NewRun) -> Uuid {
        let mut conn = self.conn().await;
        self.runs.record(&mut conn, self.scope, run).await.unwrap()
    }

    /// Moves a run to another time.
    async fn at(&self, run: Uuid, when: &str) {
        let sql = format!("UPDATE ai_runs.runs SET created_at = {when} WHERE id = '{run}'");
        let done = sqlx::query(AssertSqlSafe(sql));
        done.execute(self.test.db().pool()).await.unwrap();
    }

    async fn report(&self, query: &ReportQuery) -> Result<RunReport, RunError> {
        let mut conn = self.conn().await;
        self.runs.report(&mut conn, self.scope, query, &[]).await
    }
}

fn run(outcome: &str) -> NewRun {
    NewRun::new("reply", outcome, BIG)
}

fn paid(outcome: &str, model: &str, cost: u64, millis: u64) -> NewRun {
    let mut run = NewRun::new("reply", outcome, model);
    let mut usage = AgentUsage::default();
    usage.input_tokens = Some(100);
    usage.output_tokens = Some(10);
    usage.cost_micro_usd = Some(cost);
    run.usage = usage;
    run.duration = Some(Duration::from_millis(millis));
    run
}

fn action(tool: &str, input: Value, ok: bool) -> ActionRecord {
    ActionRecord::new(tool, input, ok, "said")
}

#[tokio::test]
async fn a_run_is_read_as_it_was_written() {
    let world = World::new().await;
    let (chat, message, rule, other) = (new_id(), new_id(), new_id(), new_id());
    let mut new = paid("replied", BIG, 1_500, 900).about("conversation", chat);
    new.trigger = Some(message);
    new.contact_label = Some("Sara\0".to_owned());
    new.fallbacks = vec![SMALL.to_owned()];
    new.served_model = Some(format!("{SMALL}-2026-01-01"));
    new.rule = Some(rule);
    new.passed_over = vec![PassedOver::new("Pictures", "it cannot see")];
    new.reason = Some("x".repeat(400));
    new.actions = vec![action(
        "playbook",
        json!({"na\0me": "Pri\0ces", "n": [1, null]}),
        true,
    )];
    new.context_ids = vec![other];
    let id = world.add(new).await;

    let mut conn = world.conn().await;
    let all = world
        .runs
        .list(&mut conn, world.scope, RunFilter::default(), 9)
        .await
        .unwrap();
    let [found] = &all[..] else { panic!("{all:?}") };
    assert_eq!(
        (found.id, found.trigger_id, found.rule_id),
        (id, Some(message), Some(rule))
    );
    assert_eq!(
        (found.subject_kind.as_deref(), found.subject_id),
        (Some("conversation"), Some(chat))
    );
    assert_eq!(
        (found.task.as_str(), found.outcome.as_str()),
        ("reply", "replied")
    );
    assert_eq!(
        (found.model.as_str(), found.requested_model.as_str()),
        (SMALL, BIG)
    );
    assert_eq!(
        (found.input_tokens, found.output_tokens),
        (Some(100), Some(10))
    );
    assert_eq!(
        (found.cost_micro_usd, found.duration_ms),
        (Some(1_500), Some(900))
    );
    assert_eq!(found.contact_label.as_deref(), Some("Sara"));
    assert_eq!(found.reason.as_ref().map(String::len), Some(300));
    assert_eq!(found.context_ids, [other]);
    let done: Vec<_> = found
        .actions
        .iter()
        .map(|a| (a.tool.as_str(), &a.input, a.ok))
        .collect();
    let (passed, input) = (
        json!({"rule": "Pictures"}),
        json!({"name": "Prices", "n": [1, null]}),
    );
    assert_eq!(
        done,
        [(ROUTE_TOOL, &passed, false), ("playbook", &input, true)]
    );
    let shown = format!("{found:?}");
    assert!(
        !shown.contains("Sara") && !shown.contains("Prices"),
        "{shown}"
    );
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn what_does_not_fit_is_left_out() {
    let world = World::new().await;
    let mut new = run("replied");
    let long = json!({"text": "x".repeat(MAX_INPUT_BYTES)});
    let named = json!({"name": "Prices", "text": "x".repeat(MAX_INPUT_BYTES)});
    // What was done stays, whatever else there was.
    new.passed_over = vec![PassedOver::new("Pictures", "no"); 9];
    new.actions = vec![action("note", long, false); MAX_ACTIONS];
    new.actions.push(action("playbook", named, true));
    new.context_ids = (0..99).map(|_| new_id()).collect();
    new.usage.cost_micro_usd = Some(u64::MAX);
    world.add(new).await;
    let mut conn = world.conn().await;
    let all = world
        .runs
        .list(&mut conn, world.scope, RunFilter::default(), 1)
        .await
        .unwrap();
    assert_eq!(
        (all[0].actions.len(), all[0].context_ids.len()),
        (MAX_ACTIONS, 50)
    );
    assert_eq!(all[0].actions[0].input, Value::Null);
    let last = &all[0].actions[MAX_ACTIONS - 1];
    assert_eq!((last.ok, &last.input), (true, &json!({"name": "Prices"})));
    assert_eq!(all[0].cost_micro_usd, Some(1_000_000_000_000));
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn names_that_the_application_does_not_have_are_refused() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    for (new, field) in [
        (NewRun::new("dance", "replied", BIG), "task"),
        (NewRun::new("reply", "danced", BIG), "outcome"),
        (NewRun::new("reply", "replied", ""), "model"),
        (run("replied").about("", new_id()), "subject"),
    ] {
        match world.runs.record(&mut conn, world.scope, new).await {
            Err(RunError::InvalidField(name)) => assert_eq!(name, field),
            other => panic!("{other:?}"),
        }
    }
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_list_goes_on_after_its_last_run() {
    let world = World::new().await;
    let chat = new_id();
    let mut ids = Vec::new();
    for n in 0..5 {
        let new = paid("replied", BIG, 10 + n, 1);
        let new = if n % 2 == 0 {
            new.about("conversation", chat)
        } else {
            new
        };
        ids.push(world.add(new).await);
    }
    // Two of the same moment are told apart by their ids.
    for id in &ids[1..3] {
        world.at(*id, "now() - interval '1 hour'").await;
    }
    world.at(ids[0], "now() - interval '31 days'").await;
    ids.reverse();
    let mut conn = world.conn().await;
    let mut filter = RunFilter::default();
    let mut found = Vec::new();
    loop {
        let page = world
            .runs
            .list(&mut conn, world.scope, filter, 2)
            .await
            .unwrap();
        let Some(last) = page.last() else { break };
        filter = filter.after(last);
        found.extend(page.iter().map(|run| run.id));
    }
    assert_eq!(found, ids);
    let about = RunFilter::about(chat);
    let page = world
        .runs
        .list(&mut conn, world.scope, about, MAX_PAGE + 1)
        .await
        .unwrap();
    assert_eq!(
        page.iter().map(|run| run.id).collect::<Vec<_>>(),
        [ids[0], ids[2], ids[4]]
    );

    let overview = world
        .runs
        .overview(&mut conn, world.scope, 1)
        .await
        .unwrap();
    assert_eq!((overview.items.len(), overview.runs_30_days), (1, 4));
    assert_eq!(overview.cost_30_days_micro_usd, 11 + 12 + 13 + 14);
    let other = ScopeId::from_uuid(new_id());
    let nothing = world.runs.overview(&mut conn, other, 9).await.unwrap();
    assert_eq!((nothing.items.len(), nothing.runs_30_days), (0, 0));
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_next_run_can_ask_what_was_done() {
    let world = World::new().await;
    let chat = new_id();
    let book = |name: &str, ok| {
        let mut new = run("replied").about("conversation", chat);
        new.actions = vec![
            action("note", json!({"name": "Hours"}), true),
            action("playbook", json!({"name": name, "why": "asked"}), ok),
        ];
        new
    };
    world.add(book("Prices", true)).await;
    world.add(book("Address", false)).await;
    let old = world.add(book("Old", true)).await;
    world.at(old, "now() - interval '13 hours'").await;
    world.add(run("skipped").about("conversation", chat)).await;
    world
        .add(run("replied").about("conversation", new_id()))
        .await;

    let since = Utc::now() - chrono::Duration::hours(12);
    let mut conn = world.conn().await;
    let mut count = async |outcomes: &[&str]| {
        let count = world
            .runs
            .count_recent(&mut conn, world.scope, chat, outcomes, since);
        count.await.unwrap()
    };
    assert_eq!(count(&["replied", "handoff"]).await, 2);
    assert_eq!(count(&["replied", "skipped"]).await, 3);
    assert_eq!(count(&[]).await, 0);
    for (outcome, name, expected) in [
        ("replied", "Prices", true),
        ("handoff", "Prices", false),
        ("replied", "Address", false),
        ("replied", "Old", false),
        ("replied", "Hours", false),
        ("replied", "Pri\0ces", true),
        ("re\0plied", "Prices", false),
    ] {
        let mut conn = world.conn().await;
        let (runs, scope) = (&world.runs, world.scope);
        let outcomes = [outcome];
        let found =
            runs.has_action_since(&mut conn, scope, chat, &outcomes, "playbook", name, since);
        assert_eq!(found.await.unwrap(), expected, "{outcome} {name}");
    }
    // Another workspace finds nothing, though it knows the id.
    let (runs, other) = (&world.runs, ScopeId::from_uuid(new_id()));
    let replied = ["replied"];
    let count = runs.count_recent(&mut conn, other, chat, &replied, since);
    assert_eq!(count.await.unwrap(), 0);
    let done = runs.has_action_since(
        &mut conn, other, chat, &replied, "playbook", "Prices", since,
    );
    assert!(!done.await.unwrap());
    let list = runs.list(&mut conn, other, RunFilter::about(chat), 9).await;
    assert!(list.unwrap().is_empty());
    drop(conn);
    world.test.cleanup().await;
}

struct Answers(Result<u32, ()>);

#[async_trait]
impl ReportSection for Answers {
    fn key(&self) -> &'static str {
        "answers"
    }

    async fn compute(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        range: &Range,
    ) -> Result<Value, RunError> {
        let more = self.0.map_err(|()| RunError::Section("answers"))?;
        let runs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ai_runs.runs WHERE scope_id = $1 AND created_at >= $2",
        )
        .bind(scope.as_uuid())
        .bind(range.since)
        .fetch_one(conn)
        .await?;
        Ok(json!({"runs": runs, "more": more}))
    }
}

#[tokio::test]
async fn a_report_counts_days_tasks_models_and_reasons() {
    let world = World::new().await;
    world.add(paid("replied", BIG, 300, 1_000)).await;
    world.add(paid("error", BIG, 100, 3_000)).await;
    let mut other = paid("replied", BIG, 1_000, 500);
    other.fallbacks = vec![SMALL.to_owned()];
    other.served_model = Some(SMALL.to_owned());
    world.add(other).await;
    // One that was skipped after it was paid for asked a model, one that was skipped before did not.
    world.add(paid("skipped", BIG, 50, 1_000)).await;
    world.add(run("skipped")).await;
    let mut free = NewRun::new("digest", "digested", "free/one");
    free.asked_model = true;
    let digest = world.add(free).await;
    world.at(digest, "now() - interval '2 days'").await;
    for (reason, at) in [
        ("angry", "0 days"),
        ("asked", "0 days"),
        ("asked", "1 day"),
        ("old", "4 days"),
    ] {
        let mut new = run("handoff");
        new.reason = Some(reason.to_owned());
        let id = world.add(new).await;
        world.at(id, &format!("now() - interval '{at}'")).await;
    }
    let mut twice = run("replied");
    let named = |name: &str, ok| action("playbook", json!({ "name": name }), ok);
    twice.actions = vec![
        named("Prices", true),
        named("Prices", true),
        named("Hours", false),
    ];
    world.add(twice).await;

    let mut conn = world.conn().await;
    let query = ReportQuery::new(3, "UTC").named_tool("playbook");
    let sections: [&dyn ReportSection; 1] = [&Answers(Ok(7))];
    let report = world
        .runs
        .report(&mut conn, world.scope, &query, &sections)
        .await
        .unwrap();
    assert_eq!((report.runs.runs, report.runs.cost_micro_usd), (10, 1_450));
    assert_eq!(
        (report.runs.input_tokens, report.runs.output_tokens),
        (400, 40)
    );
    let outcomes = [
        ("digested", 1),
        ("error", 1),
        ("handoff", 3),
        ("replied", 3),
        ("skipped", 2),
    ];
    let outcomes = outcomes.map(|(name, count)| (name.to_owned(), count));
    assert_eq!(report.runs.by_outcome, BTreeMap::from(outcomes));
    let days: Vec<_> = report
        .daily
        .iter()
        .map(|day| (day.date, day.runs))
        .collect();
    let first = report.range.first_day;
    let dates: Vec<_> = first.iter_days().take(3).collect();
    assert_eq!(days, [(dates[0], 1), (dates[1], 1), (dates[2], 8)]);
    assert_eq!(report.range.last_day, dates[2]);
    assert_eq!(
        report.daily[1].by_outcome,
        BTreeMap::from([("handoff".to_owned(), 1)])
    );

    // Without the runs that ended before a model was asked.
    let row = |row: &TaskRow| {
        let took = row.avg_duration_ms;
        (row.task.clone(), row.runs, row.cost_micro_usd, took)
    };
    let tasks: Vec<_> = report.by_task.iter().map(row).collect();
    let expected = [
        ("reply".to_owned(), 4, 1_450, Some(1_375)),
        ("digest".to_owned(), 1, 0, None),
    ];
    assert_eq!(tasks, expected);
    let models: Vec<_> = report
        .by_model
        .iter()
        .map(|row| (row.model.as_str(), row.runs))
        .collect();
    assert_eq!(models, [(SMALL, 1), (BIG, 3), ("free/one", 1)]);
    let row = |row: &ModelRow| {
        let took = row.avg_duration_ms;
        (row.cost_micro_usd, took, row.failed, row.fallbacks)
    };
    assert_eq!(row(&report.by_model[0]), (1_000, Some(500), 0, 1));
    assert_eq!(row(&report.by_model[1]), (450, Some(1_667), 1, 0));
    let counts = |all: &[mod_ai_runs::NameCount]| -> Vec<_> {
        all.iter()
            .map(|one| (one.name.clone(), one.count))
            .collect()
    };
    let reasons = [("asked".to_owned(), 2), ("angry".to_owned(), 1)];
    assert_eq!(counts(&report.handover_reasons), reasons);
    assert_eq!(counts(&report.action_counts), [("Prices".to_owned(), 1)]);
    assert_eq!(report.extra["answers"], json!({"runs": 10, "more": 7}));

    let sections: [&dyn ReportSection; 1] = [&Answers(Err(()))];
    let failed = world
        .runs
        .report(&mut conn, world.scope, &query, &sections)
        .await;
    assert!(matches!(failed, Err(RunError::Section("answers"))));
    let other = ScopeId::from_uuid(new_id());
    let nothing = world.runs.report(&mut conn, other, &query, &[]).await;
    let nothing = nothing.unwrap();
    assert_eq!((nothing.runs.runs, nothing.by_task.len()), (0, 0));
    assert!(nothing.action_counts.is_empty());
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_day_begins_at_midnight_of_the_zone() {
    let world = World::new().await;
    // One minute on both sides of the last midnight there.
    let midnight = "date_trunc('day', now(), 'Asia/Tehran')";
    for minute in ["- interval '1 minute'", "+ interval '0 minutes'"] {
        let id = world.add(run("replied")).await;
        world.at(id, &format!("{midnight} {minute}")).await;
    }
    let report = |days| ReportQuery::new(days, "Asia/Tehran");
    let two = world.report(&report(2)).await.unwrap();
    let runs: Vec<_> = two.daily.iter().map(|day| day.runs).collect();
    assert_eq!(runs, [1, 1]);
    assert_eq!(world.report(&report(1)).await.unwrap().runs.runs, 1);
    world.test.cleanup().await;
}

/// The name that a provider says can be that of another model asked for. The route cannot.
#[tokio::test]
async fn the_model_of_a_run_is_that_of_its_route() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    // Both providers call their model `large`.
    let (first, other) = ("direct/openai/large", "direct/groq/large");
    let dated = "large-2026-01-01";
    for (route, served, model) in [
        (Some(other), Some(dated), other),
        (None, Some(dated), first),
        (Some(other), None, other),
        // A route that chooses the model itself.
        (Some("other/auto"), Some("tiny"), "tiny"),
        (None, None, first),
    ] {
        let mut new = run("replied");
        first.clone_into(&mut new.model);
        new.fallbacks = vec![other.to_owned(), "other/auto".to_owned()];
        new.route = route.map(str::to_owned);
        new.served_model = served.map(str::to_owned);
        world.add(new).await;
        let last = world
            .runs
            .list(&mut conn, world.scope, RunFilter::default(), 1);
        assert_eq!(last.await.unwrap()[0].model, model, "{route:?} {served:?}");
    }
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_report_of_nothing_has_every_day() {
    let world = World::new().await;
    for zone in ["Asia/Tehran", "America/New_York", "Pacific/Kiritimati"] {
        let report = world.report(&ReportQuery::new(90, zone)).await.unwrap();
        assert_eq!((report.daily.len(), report.runs.runs), (90, 0), "{zone}");
        assert_eq!(report.runs.by_outcome.len(), 5);
        let day = Utc::now() - report.range.since;
        assert!(
            day > chrono::Duration::days(88) && day < chrono::Duration::days(91),
            "{day}"
        );
    }
    for (days, zone, field) in [
        (0, "UTC", "days"),
        (91, "UTC", "days"),
        (7, "", "time_zone"),
        (7, "Nowhere/City", "time_zone"),
    ] {
        match world.report(&ReportQuery::new(days, zone)).await {
            Err(RunError::InvalidField(name)) => assert_eq!(name, field),
            other => panic!("{other:?}"),
        }
    }
    world.test.cleanup().await;
}

#[tokio::test]
async fn the_words_of_a_contact_go_and_the_figures_stay() {
    let world = World::new().await;
    let (chat, other) = (new_id(), new_id());
    for subject in [chat, other] {
        let mut new = paid("handoff", BIG, 70, 10).about("conversation", subject);
        new.contact_label = Some("Sara".to_owned());
        new.reason = Some("called names".to_owned());
        new.actions = vec![action("note", json!({"text": "mean"}), true)];
        world.add(new).await;
    }
    let mut conn = world.conn().await;
    let stranger = ScopeId::from_uuid(new_id());
    assert_eq!(
        world
            .runs
            .forget(&mut conn, stranger, &[chat])
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        world
            .runs
            .forget(&mut conn, world.scope, &[chat])
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        world
            .runs
            .forget(&mut conn, world.scope, &[chat])
            .await
            .unwrap(),
        0
    );
    // A run about somebody else whose prompt had something from the contact.
    let mut quoting = run("replied").about("conversation", new_id());
    quoting.contact_label = Some("Anna".to_owned());
    quoting.reason = Some("as Sara said".to_owned());
    quoting.context_ids = vec![chat];
    world.add(quoting).await;
    let about = [chat];
    let forget =
        async |conn: &mut PgConnection| world.runs.forget(conn, world.scope, &about).await.unwrap();
    assert_eq!(forget(&mut conn).await, 1);
    assert_eq!(forget(&mut conn).await, 0);
    let mut all = world
        .runs
        .list(&mut conn, world.scope, RunFilter::default(), 9)
        .await
        .unwrap();
    let quoting = all.remove(0);
    assert_eq!(quoting.contact_label.as_deref(), Some("Anna"));
    assert_eq!(quoting.reason, None);
    assert_eq!(
        (all[1].contact_label.as_deref(), all[1].reason.as_deref()),
        (None, None)
    );
    assert!(all[1].actions.is_empty());
    assert_eq!(all[1].cost_micro_usd, Some(70));
    assert_eq!(
        (all[0].contact_label.as_deref(), all[0].actions.len()),
        (Some("Sara"), 1)
    );
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn old_runs_go_in_steps() {
    let world = World::new().await;
    for days in [KEEP_DAYS + 1, KEEP_DAYS + 2, KEEP_DAYS + 3, KEEP_DAYS - 1] {
        let id = world.add(run("replied")).await;
        world
            .at(id, &format!("now() - interval '{days} days'"))
            .await;
    }
    let pool = world.test.db().pool();
    assert_eq!(world.runs.prune(pool, 2).await.unwrap(), 2);
    assert_eq!(world.runs.prune(pool, 2).await.unwrap(), 1);
    assert_eq!(world.runs.prune(pool, 2).await.unwrap(), 0);
    world.test.cleanup().await;
}
