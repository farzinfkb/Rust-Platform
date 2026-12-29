//! Questions, playbooks and suggestions over a real database.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kit_db::sqlx::pool::PoolConnection;
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection, Postgres};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_knowledge::core::{FaqDraft, FaqItem, PlaybookAction, PlaybookDraft};
use mod_knowledge::{
    Accepted, AssetRefs, DISMISSED_DAYS, Knowledge, KnowledgeError, MAX_FAQ, MAX_OPEN,
    MAX_PLAYBOOKS, MIGRATIONS, Suggested, SuggestionDraft,
};
use ports::PortError;

/// The files there are, `None` while nobody can tell.
#[derive(Default)]
struct Files(Mutex<Option<HashSet<Uuid>>>);

#[async_trait]
impl AssetRefs for Files {
    async fn exist(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        ids: &[Uuid],
    ) -> Result<bool, PortError> {
        assert!(!ids.is_empty());
        let files = self.0.lock().unwrap();
        let files = files.as_ref().ok_or_else(|| PortError("away".into()))?;
        Ok(ids.iter().all(|id| files.contains(id)))
    }
}

struct World {
    test: TestDb,
    files: Arc<Files>,
    knowledge: Knowledge,
    scope: ScopeId,
}

impl World {
    async fn new() -> Self {
        let files = Arc::new(Files::default());
        Self {
            test: TestDb::new(&[&MIGRATIONS]).await,
            knowledge: Knowledge::new(files.clone()),
            files,
            scope: ScopeId::from_uuid(new_id()),
        }
    }

    async fn conn(&self) -> PoolConnection<Postgres> {
        self.test.db().pool().acquire().await.unwrap()
    }

    async fn exec(&self, sql: String) {
        let done = sqlx::query(AssertSqlSafe(sql));
        done.execute(self.test.db().pool()).await.unwrap();
    }

    fn has(&self, files: &[Uuid]) {
        *self.files.0.lock().unwrap() = Some(files.iter().copied().collect());
    }

    async fn questions(&self) -> Vec<String> {
        let mut conn = self.conn().await;
        let items = self.knowledge.faq(&mut conn, self.scope).await.unwrap();
        items.into_iter().map(|one| one.draft.question).collect()
    }

    async fn suggest(&self, draft: SuggestionDraft, source: Option<Uuid>) -> Suggested {
        let mut conn = self.conn().await;
        let done = self.knowledge.suggest(&mut conn, self.scope, draft, source);
        done.await.unwrap()
    }
}

fn faq(question: &str) -> FaqDraft {
    FaqDraft {
        question: question.to_owned(),
        answer: "Yes".to_owned(),
        keywords: vec!["open".to_owned()],
        enabled: true,
    }
}

fn hold(name: &str) -> PlaybookDraft {
    PlaybookDraft {
        name: name.to_owned(),
        applies: "somebody negotiates".to_owned(),
        action: PlaybookAction::Hold,
        text: String::new(),
        asset_ids: Vec::new(),
        keywords: vec!["discount".to_owned()],
        enabled: true,
    }
}

fn files(name: &str, asset_ids: &[Uuid]) -> PlaybookDraft {
    PlaybookDraft {
        action: PlaybookAction::SendFiles,
        asset_ids: asset_ids.to_vec(),
        ..hold(name)
    }
}

#[tokio::test]
async fn questions_are_kept_in_order() {
    let world = World::new().await;
    let (knowledge, scope) = (&world.knowledge, world.scope);
    let mut conn = world.conn().await;
    let mut items: Vec<FaqItem> = Vec::new();
    for question in [" One? ", "Two?", "Three?"] {
        let draft = faq(question);
        items.push(knowledge.add_faq(&mut conn, scope, draft).await.unwrap());
    }
    assert_eq!(items[0].draft.question, "One?");
    let [one, two, three] = [items[0].id, items[1].id, items[2].id];
    let order = [three, one, two];
    knowledge
        .reorder_faq(&mut conn, scope, &order)
        .await
        .unwrap();
    assert_eq!(world.questions().await, ["Three?", "One?", "Two?"]);
    for wrong in [
        vec![],
        vec![one, two],
        vec![one, two, two],
        vec![one, two, new_id()],
        vec![one, two, three, new_id()],
    ] {
        let refused = knowledge.reorder_faq(&mut conn, scope, &wrong).await;
        assert!(matches!(refused, Err(KnowledgeError::OrderMismatch)));
    }
    assert_eq!(world.questions().await, ["Three?", "One?", "Two?"]);

    let off = FaqDraft {
        enabled: false,
        ..faq("First?")
    };
    let changed = knowledge.change_faq(&mut conn, scope, one, off).await;
    assert_eq!(changed.unwrap().draft.question, "First?");
    assert_eq!(world.questions().await, ["Three?", "First?", "Two?"]);
    let used = knowledge.faq_in_use(&mut conn, scope).await.unwrap();
    assert_eq!(used.iter().map(|i| i.id).collect::<Vec<_>>(), [three, two]);
    knowledge.delete_faq(&mut conn, scope, three).await.unwrap();
    let again = knowledge.delete_faq(&mut conn, scope, three).await;
    assert!(matches!(again, Err(KnowledgeError::NotFound)));
    let empty = knowledge.add_faq(&mut conn, scope, faq(" ")).await;
    assert!(matches!(
        empty,
        Err(KnowledgeError::InvalidField("question"))
    ));
    drop(conn);
    world.test.cleanup().await;
}

/// Each entry tells when it was added and when its content last changed.
#[tokio::test]
async fn entries_tell_their_times() {
    let world = World::new().await;
    let (knowledge, scope) = (&world.knowledge, world.scope);
    let mut conn = world.conn().await;
    let item = knowledge.add_faq(&mut conn, scope, faq("One?")).await;
    let item = item.unwrap();
    assert_eq!(item.created_at, item.updated_at);
    let playbook = knowledge.add_playbook(&mut conn, scope, hold("One")).await;
    let playbook = playbook.unwrap();
    assert_eq!(playbook.created_at, playbook.updated_at);

    let added = "2026-01-02T03:04:05.678Z";
    for table in ["faq_items", "playbooks"] {
        world
            .exec(format!(
                "UPDATE knowledge.{table} SET created_at = '{added}', updated_at = '{added}'"
            ))
            .await;
    }
    let order = knowledge.reorder_faq(&mut conn, scope, &[item.id]).await;
    order.unwrap();
    let order = [playbook.id];
    let order = knowledge.reorder_playbooks(&mut conn, scope, &order).await;
    order.unwrap();
    let items = knowledge.faq(&mut conn, scope).await.unwrap();
    let playbooks = knowledge.playbooks(&mut conn, scope).await.unwrap();
    for entry in [
        serde_json::to_value(&items[0]).unwrap(),
        serde_json::to_value(&playbooks[0]).unwrap(),
    ] {
        assert_eq!(entry["created_at"], added);
        assert_eq!(entry["updated_at"], added);
    }

    let changed = knowledge.change_faq(&mut conn, scope, item.id, faq("Two?"));
    let changed = changed.await.unwrap();
    assert_eq!(changed.created_at, items[0].created_at);
    assert!(changed.updated_at >= item.updated_at);
    let changed = knowledge.change_playbook(&mut conn, scope, playbook.id, hold("Two"));
    let changed = changed.await.unwrap();
    assert_eq!(changed.created_at, playbooks[0].created_at);
    assert!(changed.updated_at >= playbook.updated_at);
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn nobody_reaches_another_workspace() {
    let world = World::new().await;
    let (knowledge, scope) = (&world.knowledge, world.scope);
    let other = ScopeId::from_uuid(new_id());
    let mut own = world.conn().await;
    let item = knowledge.add_faq(&mut own, scope, faq("One?")).await;
    let item = item.unwrap().id;
    let playbook = knowledge.add_playbook(&mut own, scope, hold("One")).await;
    let playbook = playbook.unwrap().id;
    let draft = SuggestionDraft::Faq(faq("New?"));
    let Suggested::New(suggested) = world.suggest(draft.clone(), None).await else {
        panic!("not new");
    };
    let conn = &mut *own;
    for refused in [
        knowledge
            .change_faq(conn, other, item, faq("x"))
            .await
            .map(drop),
        knowledge.delete_faq(conn, other, item).await,
        knowledge
            .change_playbook(conn, other, playbook, hold("x"))
            .await
            .map(drop),
        knowledge.delete_playbook(conn, other, playbook).await,
        knowledge
            .accept(conn, other, suggested, draft)
            .await
            .map(drop),
        knowledge.dismiss(conn, other, suggested).await,
    ] {
        assert!(matches!(refused, Err(KnowledgeError::NotFound)));
    }
    let refused = knowledge.reorder_faq(conn, other, &[item]).await;
    assert!(matches!(refused, Err(KnowledgeError::OrderMismatch)));
    assert!(knowledge.faq(conn, other).await.unwrap().is_empty());
    assert!(knowledge.playbooks(conn, other).await.unwrap().is_empty());
    assert!(knowledge.suggestions(conn, other).await.unwrap().is_empty());
    // The same name is free there.
    let same = knowledge.add_playbook(conn, other, hold("One")).await;
    assert!(same.is_ok());
    drop(own);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_playbook_has_a_name_of_its_own_and_files_that_exist() {
    let world = World::new().await;
    let (knowledge, scope) = (&world.knowledge, world.scope);
    let (form, price) = (new_id(), new_id());
    let mut conn = world.conn().await;
    let added = knowledge
        .add_playbook(&mut conn, scope, files("ثبت شرکت", &[form]))
        .await;
    assert!(matches!(added, Err(KnowledgeError::Assets(_))));
    world.has(&[form, price]);
    let added = knowledge
        .add_playbook(&mut conn, scope, files("ثبت شرکت", &[form, new_id()]))
        .await;
    assert!(matches!(added, Err(KnowledgeError::UnknownAsset)));
    let forms = knowledge
        .add_playbook(&mut conn, scope, files("ثبت شرکت", &[form]))
        .await
        .unwrap();
    let taken = knowledge
        .add_playbook(&mut conn, scope, hold("ثبت‌شركت"))
        .await;
    assert!(matches!(taken, Err(KnowledgeError::NameTaken)));
    let prices = knowledge
        .add_playbook(&mut conn, scope, hold("Prices"))
        .await
        .unwrap();
    let taken = knowledge
        .change_playbook(&mut conn, scope, prices.id, hold("ثبتشرکت"))
        .await;
    assert!(matches!(taken, Err(KnowledgeError::NameTaken)));

    let users = async |asset| {
        let mut conn = world.conn().await;
        let names = knowledge.playbooks_with_asset(&mut conn, scope, asset);
        names.await.unwrap()
    };
    assert_eq!(users(form).await, ["ثبت شرکت"]);
    assert!(users(price).await.is_empty());

    // One whose file has gone can be renamed, but gets no other that is gone.
    world.has(&[price]);
    let renamed = files("Forms", &[form, price]);
    let renamed = knowledge.change_playbook(&mut conn, scope, forms.id, renamed);
    assert_eq!(renamed.await.unwrap().draft.asset_ids, [form, price]);
    let more = files("Forms", &[form, new_id()]);
    let more = knowledge.change_playbook(&mut conn, scope, forms.id, more);
    assert!(matches!(more.await, Err(KnowledgeError::UnknownAsset)));

    let order = [prices.id, forms.id];
    let ordered = knowledge.reorder_playbooks(&mut conn, scope, &order).await;
    ordered.unwrap();
    let off = PlaybookDraft {
        enabled: false,
        ..hold("Prices")
    };
    let off = knowledge.change_playbook(&mut conn, scope, prices.id, off);
    off.await.unwrap();
    let all = knowledge.playbooks(&mut conn, scope).await.unwrap();
    assert_eq!(all.iter().map(|p| p.id).collect::<Vec<_>>(), order);
    let used = knowledge.playbooks_in_use(&mut conn, scope).await.unwrap();
    assert_eq!(used.len(), 1);
    assert_eq!(used[0].draft.action, PlaybookAction::SendFiles);
    drop(conn);
    world.test.cleanup().await;
}

/// Two that are added at the same time do not get the same place, and no list grows without an end.
#[tokio::test]
async fn lists_have_an_end() {
    let world = World::new().await;
    let (knowledge, scope) = (&world.knowledge, world.scope);
    for (table, columns, most) in [
        (
            "faq_items",
            "question, question_key, answer, position",
            MAX_FAQ,
        ),
        (
            "playbooks",
            "name, name_key, applies, action, text, position",
            MAX_PLAYBOOKS,
        ),
    ] {
        let values = if table == "faq_items" {
            "n::text, n::text, 'a', n"
        } else {
            "n::text, n::text, 'a', 'hold', '', n"
        };
        world
            .exec(format!(
                "INSERT INTO knowledge.{table} (id, scope_id, {columns})
                 SELECT gen_random_uuid(), '{}', {values} FROM generate_series(1, {}) n",
                scope.as_uuid(),
                most - 1
            ))
            .await;
    }
    let add = async |name: &str| {
        let mut conn = world.conn().await;
        let item = knowledge.add_faq(&mut conn, scope, faq(name)).await;
        let playbook = knowledge.add_playbook(&mut conn, scope, hold(name)).await;
        (item.map(drop), playbook.map(drop))
    };
    let (one, two) = tokio::join!(add("x"), add("y"));
    for (one, two) in [(one.0, two.0), (one.1, two.1)] {
        assert!(one.is_ok() != two.is_ok());
        let refused = one.and(two);
        assert!(matches!(refused, Err(KnowledgeError::TooMany)));
    }
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_suggestion_waits_for_a_person() {
    let world = World::new().await;
    let (knowledge, scope) = (&world.knowledge, world.scope);
    let mut conn = world.conn().await;
    let chat = new_id();
    let open = SuggestionDraft::Faq(faq("Open on Friday?"));
    let Suggested::New(first) = world.suggest(open.clone(), Some(chat)).await else {
        panic!("not new");
    };
    let same = SuggestionDraft::Faq(faq("open  on friday?"));
    assert_eq!(world.suggest(same.clone(), None).await, Suggested::Known);
    let Suggested::New(second) = world
        .suggest(SuggestionDraft::Playbook(hold("Open on Friday?")), None)
        .await
    else {
        panic!("not new");
    };
    let waiting = knowledge.suggestions(&mut conn, scope).await.unwrap();
    let ids: Vec<_> = waiting.iter().map(|one| (one.id, one.source_id)).collect();
    assert_eq!(ids, [(first, Some(chat)), (second, None)]);
    assert_eq!(waiting[0].draft, open);
    assert!(!format!("{waiting:?}").contains("Friday"));

    // One that cannot become an entry waits on.
    let bad = SuggestionDraft::Faq(faq(""));
    let refused = knowledge.accept(&mut conn, scope, first, bad).await;
    assert!(matches!(refused, Err(KnowledgeError::InvalidField(_))));
    let edited = SuggestionDraft::Faq(faq("Open on Friday or Saturday?"));
    let accepted = knowledge.accept(&mut conn, scope, first, edited.clone());
    let accepted = accepted.await.unwrap();
    assert!(!format!("{accepted:?}").contains("Friday"));
    let Accepted::Faq(item) = accepted else {
        panic!("not a question");
    };
    assert_eq!(item.draft.question, "Open on Friday or Saturday?");
    let again = knowledge
        .accept(&mut conn, scope, first, edited.clone())
        .await;
    assert!(matches!(again, Err(KnowledgeError::NotFound)));
    // What was refused is rolled back when its connection is used again or given back.
    drop(conn);
    let mut conn = world.conn().await;
    // Neither what became the entry nor what it was before is suggested again.
    assert_eq!(world.suggest(edited, None).await, Suggested::Known);
    assert_eq!(world.suggest(open, None).await, Suggested::Known);

    knowledge.dismiss(&mut conn, scope, second).await.unwrap();
    let again = knowledge.dismiss(&mut conn, scope, second).await;
    assert!(matches!(again, Err(KnowledgeError::NotFound)));
    let playbook = SuggestionDraft::Playbook(hold("open on friday?"));
    assert_eq!(
        world.suggest(playbook.clone(), None).await,
        Suggested::Known
    );
    assert!(
        knowledge
            .suggestions(&mut conn, scope)
            .await
            .unwrap()
            .is_empty()
    );
    world
        .exec(format!(
            "UPDATE knowledge.suggestions SET dismissed_at = dismissed_at - interval '{DISMISSED_DAYS} days 1 minute'"
        ))
        .await;
    let new = world.suggest(playbook.clone(), Some(chat)).await;
    assert!(matches!(new, Suggested::New(_)));
    let Accepted::Playbook(_) = ({
        let Suggested::New(id) = new else {
            panic!("not new");
        };
        let accepted = knowledge.accept(&mut conn, scope, id, playbook.clone());
        accepted.await.unwrap()
    }) else {
        panic!("not a playbook");
    };
    assert_eq!(world.suggest(playbook, None).await, Suggested::Known);
    drop(conn);
    world.test.cleanup().await;
}

#[tokio::test]
async fn suggestions_have_an_end_and_are_forgotten() {
    let world = World::new().await;
    let (knowledge, scope) = (&world.knowledge, world.scope);
    let chat = new_id();
    let insert = format!(
        "INSERT INTO knowledge.suggestions (id, scope_id, kind, name_key, draft, source_id)
         SELECT gen_random_uuid(), '{}', 'faq', n::text, '{{}}', '{chat}' FROM generate_series(1, {MAX_OPEN}) n",
        scope.as_uuid()
    );
    world.exec(insert).await;
    let new = SuggestionDraft::Faq(faq("New?"));
    assert_eq!(world.suggest(new.clone(), None).await, Suggested::Full);
    let mut conn = world.conn().await;
    let forget = knowledge.forget_source(&mut conn, ScopeId::from_uuid(new_id()), chat);
    forget.await.unwrap();
    assert_eq!(world.suggest(new.clone(), None).await, Suggested::Full);
    knowledge
        .forget_source(&mut conn, scope, chat)
        .await
        .unwrap();
    assert!(matches!(world.suggest(new, None).await, Suggested::New(_)));
    drop(conn);
    world.test.cleanup().await;
}
