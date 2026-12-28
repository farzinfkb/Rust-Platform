//! Keys of a workspace: stored, asked about, used, sealed again.

mod common;

use common::*;
use kit_db::new_id;
use kit_egress::Secret;
use kit_llm::core::ProviderId;
use kit_llm::{KeyCheck, KeyContext, KeyError, KeyResolver, ListError, ListedModel};
use kit_tenant::ScopeId;
use mod_ai_usage::core::KeySource;
use mod_ai_usage::{KeySources, KeyState, KeyVault, StoredKey, UsageError};
use ports::account::AccountDataPort;

const ANTHROPIC: ProviderId = ProviderId::Anthropic;

async fn set(world: &World, key: &str) -> Result<StoredKey, UsageError> {
    let key = Secret::new(key);
    let set = world.keys.set(world.scope, ANTHROPIC, &key, Some(PERSON));
    set.await
}

async fn stored(world: &World) -> Option<StoredKey> {
    let list = world.keys.list(world.scope).await.unwrap();
    assert_eq!(list.len(), ProviderId::ALL.len());
    let mut with = list.into_iter().filter(|info| info.key.is_some());
    let found = with.next();
    assert!(with.next().is_none());
    found.and_then(|info| info.key)
}

async fn resolve(world: &World, scope: ScopeId, provider: ProviderId) -> Result<String, KeyError> {
    let call = KeyContext::new(Some(scope), provider, REPLY);
    let key = world.keys.resolve(&call).await?;
    Ok(key.expose().to_owned())
}

#[tokio::test]
async fn a_key_is_stored_once_the_provider_knows_it() {
    let world = World::new().await;
    *world.office.says.lock().unwrap() = KeyCheck::Invalid;
    assert!(matches!(
        set(&world, OWN_KEY).await,
        Err(UsageError::KeyInvalid)
    ));
    *world.office.says.lock().unwrap() = KeyCheck::Unreachable;
    assert!(matches!(
        set(&world, OWN_KEY).await,
        Err(UsageError::ProviderUnreachable)
    ));
    assert_eq!(stored(&world).await, None);
    world.office.shown.lock().unwrap().clear();
    let long = "k".repeat(401);
    for odd in [
        "short",
        "with a space in the middle",
        "\u{6a9}\u{644}\u{6cc}\u{62f}-0123456789abc",
        &long,
    ] {
        assert!(
            matches!(set(&world, odd).await, Err(UsageError::KeyInvalid)),
            "{odd}"
        );
    }
    assert!(
        world.office.shown.lock().unwrap().is_empty(),
        "nobody was asked about those"
    );

    *world.office.says.lock().unwrap() = WORKS;
    let key = set(&world, OWN_KEY).await.unwrap();
    assert_eq!((key.last4.as_str(), key.state), ("abcd", KeyState::Ok));
    assert_eq!(
        (key.limit_micro_usd, key.usage_micro_usd),
        (Some(5_000_000), Some(1_000))
    );
    assert_eq!(key.added_by, Some(PERSON));
    assert_eq!(stored(&world).await, Some(key));
    let plain = format!("provider_keys WHERE position('{OWN_KEY}'::bytea IN secret) > 0");
    assert_eq!(world.count(&plain).await, 0);

    *world.office.says.lock().unwrap() = KeyCheck::NotPermitted;
    let key = set(&world, "another-key-0123456789wxyz").await.unwrap();
    assert_eq!(
        (key.last4.as_str(), key.state, key.limit_micro_usd),
        ("wxyz", KeyState::Limited, None)
    );
    assert_eq!(world.count("provider_keys").await, 1);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_call_gets_the_key_of_its_workspace_and_else_the_shared_one() {
    let world = World::new().await;
    let other = ScopeId::from_uuid(new_id());
    world.own_key(ProviderId::OpenRouter).await;
    world.own_key(ANTHROPIC).await;
    let gateway = ProviderId::OpenRouter;
    assert_eq!(
        resolve(&world, world.scope, gateway).await.unwrap(),
        OWN_KEY
    );
    assert_eq!(resolve(&world, other, gateway).await.unwrap(), "sk-shared");
    assert_eq!(
        resolve(&world, other, ANTHROPIC).await,
        Err(KeyError::Missing)
    );
    let app = KeyContext::new(None, gateway, REPLY);
    assert_eq!(
        world.keys.resolve(&app).await.unwrap().expose(),
        "sk-shared"
    );

    let providers = [gateway, ANTHROPIC, gateway];
    let own = world
        .keys
        .sources(world.scope, &providers, REPLY)
        .await
        .unwrap();
    assert_eq!(
        own,
        [(gateway, KeySource::Own), (ANTHROPIC, KeySource::Own)]
    );
    let shared = world.keys.sources(other, &providers, REPLY).await.unwrap();
    assert_eq!(shared, [(gateway, KeySource::Shared)]);
    assert!(world.keys.is_usable(other).await.unwrap());

    // A key that cannot be read stops nobody who has another one before it.
    struct Broken;
    #[async_trait::async_trait]
    impl KeyResolver for Broken {
        async fn resolve(&self, call: &KeyContext<'_>) -> Result<Secret, KeyError> {
            match call.provider {
                ProviderId::OpenRouter => Ok(Secret::new("sk-shared")),
                _ => Err(KeyError::Unavailable),
            }
        }

        fn is_configured(&self) -> bool {
            true
        }
    }
    let vault = std::sync::Arc::new(key(1));
    let office = world.office.clone();
    let broken = std::sync::Arc::new(Broken);
    let keys = mod_ai_usage::KeyVault::new(world.pool().clone(), vault, broken, office);
    let found = keys.sources(other, &[gateway, ANTHROPIC], REPLY).await;
    assert_eq!(found.unwrap(), [(gateway, KeySource::Shared)]);
    let found = keys.sources(other, &[ANTHROPIC, gateway], REPLY).await;
    assert_eq!(found, Err(KeyError::Unavailable));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_key_that_cannot_be_opened_is_not_paid_by_somebody_else() {
    let world = World::new().await;
    world.own_key(ProviderId::OpenRouter).await;
    // A sealed key opens for its own workspace and provider only.
    world
        .exec("UPDATE ai_usage.provider_keys SET provider = 'anthropic'")
        .await;
    assert_eq!(
        resolve(&world, world.scope, ANTHROPIC).await,
        Err(KeyError::Unavailable)
    );
    let state = world
        .keys
        .check(world.scope, ANTHROPIC)
        .await
        .unwrap()
        .state;
    assert_eq!(state, KeyState::Invalid);
    let models = world.keys.models(world.scope, ANTHROPIC).await;
    assert!(matches!(models, Err(UsageError::Vault)));
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_key_is_asked_about_again() {
    let world = World::new().await;
    let check = || world.keys.check(world.scope, ANTHROPIC);
    assert!(matches!(check().await, Err(UsageError::KeyNotSet)));
    set(&world, OWN_KEY).await.unwrap();
    *world.office.says.lock().unwrap() = KeyCheck::Unreachable;
    let key = check().await.unwrap();
    assert_eq!(
        (key.state, key.limit_micro_usd),
        (KeyState::Unreachable, Some(5_000_000))
    );
    *world.office.says.lock().unwrap() = KeyCheck::Ok {
        limit_micro_usd: None,
        usage_micro_usd: Some(7),
    };
    let key = check().await.unwrap();
    assert_eq!(
        (key.state, key.limit_micro_usd, key.usage_micro_usd),
        (KeyState::Ok, None, Some(7))
    );
    assert!(
        world
            .office
            .shown
            .lock()
            .unwrap()
            .iter()
            .all(|key| key == OWN_KEY)
    );
    assert!(world.keys.remove(world.scope, ANTHROPIC).await.unwrap());
    assert!(!world.keys.remove(world.scope, ANTHROPIC).await.unwrap());
    world.test.cleanup().await;
}

#[tokio::test]
async fn models_are_those_of_the_own_key() {
    let world = World::new().await;
    let models = || world.keys.models(world.scope, ANTHROPIC);
    assert!(matches!(models().await, Err(UsageError::KeyNotSet)));
    set(&world, OWN_KEY).await.unwrap();
    let one = ListedModel {
        route: DIRECT.to_owned(),
        name: "X".to_owned(),
    };
    *world.office.models.lock().unwrap() = Ok(vec![one.clone()]);
    assert_eq!(models().await.unwrap(), [one]);
    *world.office.models.lock().unwrap() = Err(ListError::NotPermitted);
    assert!(matches!(models().await, Err(UsageError::KeyLimited)));
    *world.office.models.lock().unwrap() = Err(ListError::Unreachable);
    assert!(matches!(
        models().await,
        Err(UsageError::ProviderUnreachable)
    ));
    assert_eq!(stored(&world).await.unwrap().state, KeyState::Ok);
    *world.office.models.lock().unwrap() = Err(ListError::InvalidKey);
    assert!(matches!(models().await, Err(UsageError::KeyInvalid)));
    assert_eq!(stored(&world).await.unwrap().state, KeyState::Invalid);
    world.test.cleanup().await;
}

#[tokio::test]
async fn keys_are_sealed_again_with_a_new_one() {
    let world = World::new().await;
    world.own_key(ANTHROPIC).await;
    world.own_key(ProviderId::OpenRouter).await;
    let (old, new) = (key(1), key(2));
    let run = async |dry| {
        KeyVault::reseal(world.test.db(), &old, &new, 1, dry)
            .await
            .unwrap()
    };
    assert_eq!(run(true).await.resealed, 2);
    assert_eq!(
        resolve(&world, world.scope, ANTHROPIC).await.unwrap(),
        OWN_KEY
    );
    assert_eq!(run(false).await.resealed, 2);
    assert_eq!(
        resolve(&world, world.scope, ANTHROPIC).await,
        Err(KeyError::Unavailable)
    );
    assert_eq!(run(false).await.resealed, 0);
    world.test.cleanup().await;
}

#[tokio::test]
async fn an_account_that_goes_leaves_its_keys() {
    let world = World::new().await;
    world.own_key(ANTHROPIC).await;
    let mut conn = world.conn().await;
    let told = world.usage.export(&mut conn, PERSON).await.unwrap();
    assert_eq!(told[0].key, "ai_keys");
    let text = told[0].data.to_string();
    assert!(
        text.contains("anthropic") && !text.contains("abcd"),
        "{text}"
    );
    world.usage.anonymise(&mut conn, PERSON).await.unwrap();
    let key = stored(&world).await.unwrap();
    assert_eq!((key.added_by, key.last4.as_str()), (None, "abcd"));
    drop(conn);
    world.test.cleanup().await;
}
