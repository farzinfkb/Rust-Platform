//! Rules that choose the model.

mod common;

use common::*;
use kit_db::new_id;
use kit_rules::{Compare, Facts, GroupSpec, RuleSchema};
use kit_tenant::ScopeId;
use mod_ai_usage::{
    MAX_MODEL_RULES, ModelConfig, ModelRule, ModelRules, ModelSource, Reads, ResolvedModel,
    RuleDraft, UsageError, Why,
};
use ports::llm_catalog::ModelNeed::{self, Image, Tools};
use serde_json::json;

fn rules(world: &World) -> ModelRules {
    let schema = RuleSchema::new([
        GroupSpec::new("keywords", "text", Compare::Contains),
        GroupSpec::new("channels", "channel", Compare::Exact),
    ]);
    ModelRules::new(world.usage.clone(), schema.unwrap())
}

fn draft(name: &str, word: &str, model: &str) -> RuleDraft {
    let conditions = json!({"keywords": [word]});
    RuleDraft::new(name, vec![REPLY.to_owned()], conditions, model)
}

async fn add(world: &World, draft: RuleDraft) -> Result<ModelRule, UsageError> {
    let rules = rules(world);
    let checked = rules.check(&*world.catalog, draft, None).await?;
    rules
        .create(&mut *world.conn().await, world.scope, &checked)
        .await
}

async fn change(
    world: &World,
    rule: &ModelRule,
    draft: RuleDraft,
) -> Result<ModelRule, UsageError> {
    let rules = rules(world);
    let checked = rules.check(&*world.catalog, draft, Some(rule)).await?;
    let mut conn = world.conn().await;
    rules
        .update(&mut conn, world.scope, rule.id, &checked)
        .await
}

async fn resolve(world: &World, text: &str, inputs: &[ModelNeed]) -> ResolvedModel {
    let config = ModelConfig {
        main: MAIN.to_owned(),
        task: None,
        fallbacks: vec![SPARE.to_owned(), MAIN.to_owned(), "seeing/one".to_owned()],
    };
    let set = rules(world)
        .load(&mut *world.conn().await, world.scope, REPLY)
        .await
        .unwrap();
    let facts = Facts::new().with("text", [text]);
    set.resolve(&*world.catalog, &config, &facts, inputs).await
}

fn models(world: &World, models: &[(&str, &[ModelNeed])]) {
    *world.catalog.models.lock().unwrap() = able(models);
}

#[tokio::test]
async fn the_first_rule_that_matches_chooses() {
    let world = World::new().await;
    let refund = add(&world, draft(" Refunds ", "refund", "careful/one"))
        .await
        .unwrap();
    assert_eq!(refund.name, "Refunds");
    let mut money = draft("Money", "money", "rich/one");
    money.fallbacks = vec!["rich/two".to_owned()];
    let money = add(&world, money).await.unwrap();
    let mut off = draft("Off", "hello", "off/one");
    off.enabled = false;
    add(&world, off).await.unwrap();

    let chosen = resolve(&world, "I want a REFUND of my money", &[]).await;
    assert_eq!(chosen.model, "careful/one");
    assert_eq!(
        chosen.fallbacks,
        [SPARE, MAIN, "seeing/one"],
        "those of the settings"
    );
    let by = |rule: &ModelRule| ModelSource::Rule {
        id: rule.id,
        name: rule.name.clone(),
    };
    assert_eq!(chosen.source, by(&refund));

    let ids = [money.id, refund.id];
    let mut conn = world.conn().await;
    let order = rules(&world).reorder(&mut conn, world.scope, &ids).await;
    assert!(
        matches!(order, Err(UsageError::OrderMismatch)),
        "one is missing"
    );
    let all = rules(&world).list(&mut conn, world.scope).await.unwrap();
    let ids: Vec<_> = [1, 0, 2].map(|at: usize| all[at].id).to_vec();
    rules(&world)
        .reorder(&mut conn, world.scope, &ids)
        .await
        .unwrap();
    let chosen = resolve(&world, "I want a REFUND of my money", &[]).await;
    assert_eq!(
        (chosen.source, chosen.fallbacks),
        (by(&money), vec!["rich/two".to_owned()])
    );

    let none = resolve(&world, "hello", &[]).await;
    assert_eq!(
        (none.model.as_str(), none.source),
        (MAIN, ModelSource::Main)
    );
    assert_eq!(
        none.fallbacks,
        [SPARE, "seeing/one"],
        "never the model itself"
    );
    let digest = rules(&world)
        .load(&mut conn, world.scope, DIGEST)
        .await
        .unwrap();
    assert!(digest.facts_needed().is_empty(), "no rule is for this task");
    let reply = rules(&world)
        .load(&mut conn, world.scope, REPLY)
        .await
        .unwrap();
    assert_eq!(
        reply.facts_needed().into_iter().collect::<Vec<_>>(),
        ["text"]
    );
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_rule_whose_model_is_not_able_is_passed_over() {
    let world = World::new().await;
    for (name, model) in [
        ("Gone", "gone/one"),
        ("Mute", "mute/one"),
        ("Blind", "blind/one"),
        ("Good", "good/one"),
    ] {
        add(&world, draft(name, "hi", model)).await.unwrap();
    }
    models(
        &world,
        &[
            ("mute/one", &[Image]),
            ("blind/one", &[Tools]),
            ("good/one", &[Tools, Image]),
            (SPARE, &[Tools]),
            ("seeing/one", &[Tools, Image]),
        ],
    );
    let chosen = resolve(&world, "hi", &[Image]).await;
    assert_eq!(
        (chosen.model.as_str(), chosen.reads),
        ("good/one", Reads::All)
    );
    let skipped: Vec<_> = chosen
        .skipped
        .iter()
        .map(|one| (one.name.as_str(), one.why))
        .collect();
    assert_eq!(
        skipped,
        [
            ("Gone", Why::Unknown),
            ("Mute", Why::Tools),
            ("Blind", Why::Image)
        ]
    );
    assert_eq!(
        chosen.fallbacks,
        ["seeing/one"],
        "the others would not see the picture"
    );
    assert_eq!(chosen.text_fallbacks, [SPARE, MAIN, "seeing/one"]);
    assert_eq!(
        resolve(&world, "hi", &[]).await.model,
        "blind/one",
        "there is nothing to see"
    );

    // The model of the settings is used all the same.
    let main = resolve(&world, "else", &[Image]).await;
    assert_eq!((main.model.as_str(), main.reads), (MAIN, Reads::No));
    assert_eq!(main.fallbacks, [SPARE, "seeing/one"]);

    *world.catalog.models.lock().unwrap() = None;
    let unsure = resolve(&world, "hi", &[Image]).await;
    assert_eq!(
        (unsure.model.as_str(), unsure.reads),
        ("gone/one", Reads::Unknown)
    );
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_rule_is_checked_before_it_is_stored() {
    let world = World::new().await;
    let good = || draft("Good", "hi", MAIN);
    let with = |change: fn(&mut RuleDraft)| {
        let mut draft = good();
        change(&mut draft);
        draft
    };
    for (draft, field) in [
        (with(|d| d.name = " ".to_owned()), "name"),
        (with(|d| d.name = "a\0b".to_owned()), "name"),
        (with(|d| d.name = "x".repeat(81)), "name"),
        (with(|d| d.tasks.clear()), "tasks"),
        (with(|d| d.tasks.push("unheard of".to_owned())), "tasks"),
        (with(|d| d.tasks.push(REPLY.to_owned())), "tasks"),
        (
            with(|d| d.conditions = json!({"keywords": []})),
            "conditions",
        ),
        (
            with(|d| d.conditions = json!({"moods": ["bad"]})),
            "conditions",
        ),
        (with(|d| d.model = "no route".to_owned()), "model"),
        (with(|d| d.fallbacks = vec![MAIN.to_owned()]), "fallbacks"),
        (
            with(|d| d.fallbacks = vec![SPARE.to_owned(); 2]),
            "fallbacks",
        ),
        (
            with(|d| d.fallbacks = (0..9).map(|n| format!("a/{n}")).collect()),
            "fallbacks",
        ),
    ] {
        match add(&world, draft).await {
            Err(UsageError::InvalidField(name)) => assert_eq!(name, field),
            other => panic!("{field}: {other:?}"),
        }
    }
    models(&world, &[(MAIN, &[Tools]), ("mute/one", &[])]);
    let unknown = with(|d| d.fallbacks = vec!["gone/one".to_owned()]);
    assert!(
        matches!(add(&world, unknown).await, Err(UsageError::ModelUnknown(model)) if model == "gone/one")
    );
    let mute = with(|d| d.model = "mute/one".to_owned());
    assert!(matches!(
        add(&world, mute).await,
        Err(UsageError::ModelLacks { need: Tools, .. })
    ));
    add(&world, good()).await.unwrap();
    let again = with(|d| d.name = "GOOD".to_owned());
    assert!(matches!(
        add(&world, again).await,
        Err(UsageError::RuleNameTaken)
    ));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_rule_whose_model_has_gone_can_still_be_changed() {
    let world = World::new().await;
    let mut new = draft("Mute", "hi", "mute/one");
    new.tasks = vec![DIGEST.to_owned()];
    models(&world, &[("mute/one", &[])]);
    let rule = add(&world, new).await.unwrap();
    models(&world, &[(MAIN, &[Tools])]);
    let mut off = rule.clone().draft();
    off.enabled = false;
    let rule = change(&world, &rule, off).await.unwrap();
    assert!(!rule.enabled);
    let mut wider = rule.clone().draft();
    wider.tasks.push(REPLY.to_owned());
    let wider = change(&world, &rule, wider).await;
    assert!(
        matches!(wider, Err(UsageError::ModelUnknown(_))),
        "another task needs more"
    );
    let mut moved = rule.clone().draft();
    moved.model = "gone/two".to_owned();
    let moved = change(&world, &rule, moved).await;
    assert!(matches!(moved, Err(UsageError::ModelUnknown(_))));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_rule_of_another_workspace_is_not_found() {
    let world = World::new().await;
    let rule = add(&world, draft("Mine", "hi", MAIN)).await.unwrap();
    let other = ScopeId::from_uuid(new_id());
    let rules = rules(&world);
    let mut conn = world.conn().await;
    let checked = rules
        .check(&*world.catalog, rule.clone().draft(), None)
        .await
        .unwrap();
    let not_found = |result: Result<ModelRule, UsageError>| {
        assert!(
            matches!(result, Err(UsageError::RuleNotFound)),
            "{result:?}"
        );
    };
    not_found(rules.get(&mut conn, other, rule.id).await);
    not_found(rules.update(&mut conn, other, rule.id, &checked).await);
    let gone = rules.delete(&mut conn, other, rule.id).await;
    assert!(matches!(gone, Err(UsageError::RuleNotFound)));
    let order = rules.reorder(&mut conn, other, &[rule.id]).await;
    assert!(matches!(order, Err(UsageError::OrderMismatch)));
    assert_eq!(
        rules.get(&mut conn, world.scope, rule.id).await.unwrap(),
        rule
    );
    rules.delete(&mut conn, world.scope, rule.id).await.unwrap();
    assert!(rules.list(&mut conn, world.scope).await.unwrap().is_empty());
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn there_are_only_so_many_rules() {
    let world = World::new().await;
    for n in 0..MAX_MODEL_RULES {
        add(&world, draft(&format!("Rule {n}"), "hi", MAIN))
            .await
            .unwrap();
    }
    let more = add(&world, draft("One more", "hi", MAIN)).await;
    assert!(matches!(more, Err(UsageError::TooManyRules)));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_rule_that_cannot_be_read_any_more_never_matches() {
    let world = World::new().await;
    add(&world, draft("Old", "hi", "old/one")).await.unwrap();
    world
        .exec(r#"UPDATE ai_usage.model_rules SET conditions = '{"moods": ["bad"]}'"#)
        .await;
    assert_eq!(resolve(&world, "hi", &[]).await.source, ModelSource::Main);
    world.test.cleanup().await;
}
