//! PostgreSQL knowledge core. Actor identities must come from trusted authentication.
//! Grant/revoke are administrative provisioning APIs, never exposed as client tools.
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use wk_contracts::CardSubmission;
pub mod activity;
pub mod admin;
pub mod admin_users;
pub mod browser;
pub mod change_context;
mod code_anchors;
pub mod code_provenance;
pub mod collector_epoch;
pub mod devices;
pub mod evidence;
pub mod graph;
mod lexical;
pub mod lifecycle;
pub mod personal;
pub mod personal_tokens;
mod pool;
pub mod preflight;
pub use pool::PoolConfig;
pub mod retention;
pub mod semantic;
pub mod share;
pub mod signed_evidence;
pub mod team;
pub mod team_work;
#[derive(Clone)]
pub struct Actor {
    pub org: String,
    pub user: String,
}
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("access denied")]
    Denied,
    #[error("not found")]
    NotFound,
    #[error("invalid submission")]
    Invalid,
    #[error("storage unavailable")]
    Storage,
    #[error("conflict")]
    Conflict,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Card {
    pub id: uuid::Uuid,
    pub body: CardSubmission,
    pub revision: i64,
    pub published: bool,
}
#[derive(Clone)]
pub struct Knowledge {
    pool: PgPool,
    device_guard: Option<devices::DeviceGuard>,
    /// Where operators let an author's `assistant_written` cards publish on submit.
    auto_publish: AutoPublish,
}
/// Deployment setting for publish on submit (`WK_AUTO_PUBLISH_PRODUCTS`). On for every
/// product unless the operator turns it off or narrows it; the collector still has to ask.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AutoPublish {
    #[default]
    All,
    Off,
    Only(Vec<String>),
}
/// The server only ever receives summaries, never raw conversation, so it screens them as
/// written text. Drafts quoted from a conversation get the stricter raw screen on the
/// developer's machine before they are sent.
fn validate_shared_body(body: &serde_json::Value) -> Result<(), Error> {
    if wk_summarize::written_sensitive(&body.to_string()) {
        Err(Error::Invalid)
    } else {
        Ok(())
    }
}
fn db(_: sqlx::Error) -> Error {
    Error::Storage
}
fn decode(row: sqlx::postgres::PgRow) -> Result<Card, Error> {
    Ok(Card {
        id: row.try_get("id").map_err(db)?,
        body: serde_json::from_value(row.try_get("body").map_err(db)?)
            .map_err(|_| Error::Storage)?,
        revision: row.try_get("revision").map_err(db)?,
        published: row.try_get("published").map_err(db)?,
    })
}
impl Knowledge {
    async fn actor_tx(
        &self,
        actor: &Actor,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, Error> {
        self.actor_tx_scoped(actor, None).await
    }
    // One product gate before any device/membership/source row lock. Writers and
    // preflight validation share it, including relationship insertion/removal.
    async fn code_tx(
        &self,
        actor: &Actor,
        product: &str,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, Error> {
        self.actor_tx_scoped(actor, Some((product, false))).await
    }
    // `code_tx` for read-only work: the same product gate, held shared (see
    // `share_administration`), so concurrent lookups do not serialize.
    async fn read_tx(
        &self,
        actor: &Actor,
        product: &str,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, Error> {
        self.actor_tx_scoped(actor, Some((product, true))).await
    }
    async fn actor_tx_scoped(
        &self,
        actor: &Actor,
        product: Option<(&str, bool)>,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, Error> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT set_config('wk.org',$1,true),set_config('wk.user',$2,true)")
            .bind(&actor.org)
            .bind(&actor.user)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        match product {
            Some((p, true)) => Self::share_administration(&mut tx, actor, p).await?,
            Some((p, false)) => Self::lock_administration(&mut tx, actor, p).await?,
            None => {}
        }
        self.lock_device(&mut tx, actor).await?;
        Ok(tx)
    }
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            device_guard: None,
            auto_publish: Default::default(),
        }
    }
    /// Deployment configuration only (`WK_AUTO_PUBLISH_PRODUCTS`); no API can change it.
    pub fn with_auto_publish_products(mut self, setting: AutoPublish) -> Result<Self, Error> {
        if let AutoPublish::Only(products) = &setting {
            if products.iter().any(|p| !wk_contracts::valid_id(p)) {
                return Err(Error::Invalid);
            }
        }
        self.auto_publish = setting;
        Ok(self)
    }
    pub(crate) fn auto_publish_enabled(&self, product: &str) -> bool {
        match &self.auto_publish {
            AutoPublish::All => true,
            AutoPublish::Off => false,
            AutoPublish::Only(products) => products.iter().any(|p| p == product),
        }
    }
    pub async fn connect(url: &str) -> Result<Self, Error> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(url)
            .await
            .map_err(db)?;
        let result = Self {
            pool,
            device_guard: None,
            auto_publish: Default::default(),
        };
        result.migrate().await?;
        Ok(result)
    }
    /// Production application connection: never performs DDL.
    pub async fn open(url: &str) -> Result<Self, Error> {
        Self::open_with_config(url, PoolConfig::default()).await
    }
    pub async fn open_with_config(url: &str, config: PoolConfig) -> Result<Self, Error> {
        Ok(Self {
            device_guard: None,
            auto_publish: Default::default(),
            pool: config.connect(url).await?,
        })
    }
    pub async fn ready(&self) -> Result<(), Error> {
        let versions: Vec<i32> =
            sqlx::query_scalar("SELECT version FROM public.wk_schema_migrations ORDER BY version")
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        if versions != (1..=22).collect::<Vec<_>>() {
            return Err(Error::Storage);
        }
        Ok(())
    }
    /// Run only with the deployment migration role, before starting app processes.
    pub async fn migrate(&self) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT pg_advisory_xact_lock(733091)")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::raw_sql(
            "CREATE TABLE IF NOT EXISTS wk_schema_migrations(version INTEGER PRIMARY KEY)",
        )
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        for (version, source) in [
            (1, include_str!("../../../migrations/server/0001.sql")),
            (2, include_str!("../../../migrations/server/0002.sql")),
            (3, include_str!("../../../migrations/server/0003.sql")),
            (4, include_str!("../../../migrations/server/0004.sql")),
            (5, include_str!("../../../migrations/server/0005.sql")),
            (6, include_str!("../../../migrations/server/0006.sql")),
            (7, include_str!("../../../migrations/server/0007.sql")),
            (8, include_str!("../../../migrations/server/0008.sql")),
            (9, include_str!("../../../migrations/server/0009.sql")),
            (10, include_str!("../../../migrations/server/0010.sql")),
            (11, include_str!("../../../migrations/server/0011.sql")),
            (12, include_str!("../../../migrations/server/0012.sql")),
            (13, include_str!("../../../migrations/server/0013.sql")),
            (14, include_str!("../../../migrations/server/0014.sql")),
            (15, include_str!("../../../migrations/server/0015.sql")),
            (16, include_str!("../../../migrations/server/0016.sql")),
            (17, include_str!("../../../migrations/server/0017.sql")),
            (18, include_str!("../../../migrations/server/0018.sql")),
            (19, include_str!("../../../migrations/server/0019.sql")),
            (20, include_str!("../../../migrations/server/0020.sql")),
            (21, include_str!("../../../migrations/server/0021.sql")),
            (22, include_str!("../../../migrations/server/0022.sql")),
        ] {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM wk_schema_migrations WHERE version=$1)",
            )
            .bind(version)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if !exists {
                sqlx::raw_sql(source).execute(&mut *tx).await.map_err(db)?;
                sqlx::query("INSERT INTO wk_schema_migrations(version) VALUES($1)")
                    .bind(version)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
            }
        }
        tx.commit().await.map_err(db)
    }
    /// Administrative bootstrap only. The public HTTP router does not expose this.
    pub async fn grant(
        &self,
        actor: &Actor,
        product: &str,
        services: &[String],
        review: bool,
    ) -> Result<(), Error> {
        if actor.org.is_empty()
            || actor.user.is_empty()
            || !wk_contracts::valid_id(product)
            || services.is_empty()
            || services.iter().any(|s| !wk_contracts::valid_id(s))
        {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        Self::lock_administration(&mut tx, actor, product).await?;
        Self::lock_registration(&mut tx, actor).await?;
        sqlx::query("INSERT INTO products(org,id) VALUES($1,$2) ON CONFLICT DO NOTHING")
            .bind(&actor.org)
            .bind(product)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("SELECT id FROM registered_devices WHERE org=$1 AND product=$2 AND owner=$3 ORDER BY id FOR UPDATE").bind(&actor.org).bind(product).bind(&actor.user).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("UPDATE registered_devices SET revoked_at=now(),revision=revision+1 WHERE org=$1 AND product=$2 AND owner=$3 AND revoked_at IS NULL AND NOT($4::text[] @> services)").bind(&actor.org).bind(product).bind(&actor.user).bind(services).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("INSERT INTO memberships(org,product,user_id,services,can_review) VALUES($1,$2,$3,$4,$5) ON CONFLICT(org,product,user_id) DO UPDATE SET services=excluded.services,can_review=excluded.can_review,policy_revision=memberships.policy_revision+1").bind(&actor.org).bind(product).bind(&actor.user).bind(services).bind(review).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("DELETE FROM product_admins WHERE org=$1 AND product=$2 AND user_id=$3 AND NOT($4::text[] @> services)").bind(&actor.org).bind(product).bind(&actor.user).bind(services).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("INSERT INTO audit_events(org,product,user_id,action,entity_id,target_user) VALUES($1,$2,current_user::text,'operator_member_put','00000000-0000-0000-0000-000000000000',$3)").bind(&actor.org).bind(product).bind(&actor.user).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }
    pub async fn revoke(&self, actor: &Actor, product: &str) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        Self::lock_administration(&mut tx, actor, product).await?;
        Self::lock_registration(&mut tx, actor).await?;
        sqlx::query("SELECT id FROM registered_devices WHERE org=$1 AND product=$2 AND owner=$3 ORDER BY id FOR UPDATE").bind(&actor.org).bind(product).bind(&actor.user).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("UPDATE registered_devices SET revoked_at=now(),revision=revision+1 WHERE org=$1 AND product=$2 AND owner=$3 AND revoked_at IS NULL").bind(&actor.org).bind(product).bind(&actor.user).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("DELETE FROM memberships WHERE org=$1 AND product=$2 AND user_id=$3")
            .bind(&actor.org)
            .bind(product)
            .bind(&actor.user)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        Self::revoke_personal_tokens_in(&mut tx, &actor.org, &actor.user, product).await?;
        sqlx::query("INSERT INTO audit_events(org,product,user_id,action,entity_id,target_user) VALUES($1,$2,current_user::text,'operator_member_remove','00000000-0000-0000-0000-000000000000',$3)").bind(&actor.org).bind(product).bind(&actor.user).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }

    pub async fn submit(
        &self,
        actor: &Actor,
        product: &str,
        body: CardSubmission,
    ) -> Result<Card, Error> {
        self.device_scope(product, &body.service_ids)?;
        let mut tx = self.code_tx(actor, product).await?;
        let result = Self::submit_in_transaction(&mut tx, actor, product, body).await?;
        tx.commit().await.map_err(db)?;
        Ok(result)
    }
    pub(crate) async fn submit_in_transaction(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        actor: &Actor,
        product: &str,
        body: CardSubmission,
    ) -> Result<Card, Error> {
        body.validate().map_err(|_| Error::Invalid)?;
        if body.base_revision.is_some() {
            return Err(Error::Conflict);
        }
        let policy = i64::try_from(body.policy_revision).map_err(|_| Error::Invalid)?;
        let value = serde_json::to_value(&body).map_err(|_| Error::Invalid)?;
        validate_shared_body(&value)?;
        // Lock the membership row through insertion so concurrent revocation has an order.
        let allowed=sqlx::query("SELECT 1 FROM memberships WHERE org=$1 AND product=$2 AND user_id=$3 AND services @> $4::text[] AND policy_revision=$5 FOR SHARE").bind(&actor.org).bind(product).bind(&actor.user).bind(&body.service_ids).bind(policy).fetch_optional(&mut **tx).await.map_err(db)?;
        if allowed.is_none() {
            return Err(Error::Denied);
        }
        let row=sqlx::query("INSERT INTO cards(id,org,product,author,idempotency_key,services,body,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,COALESCE(to_timestamp($8::bigint/1000.0),now())) ON CONFLICT(org,product,author,idempotency_key) DO NOTHING RETURNING id,body,revision,published").bind(uuid::Uuid::new_v4()).bind(&actor.org).bind(product).bind(&actor.user).bind(&body.idempotency_key).bind(&body.service_ids).bind(&value).bind(body.observed_at_ms).fetch_optional(&mut **tx).await.map_err(db)?;
        let result = match row {
            Some(row) => decode(row)?,
            None => {
                let row=sqlx::query("SELECT id,body,revision,published FROM cards WHERE org=$1 AND product=$2 AND author=$3 AND idempotency_key=$4 AND NOT withdrawn").bind(&actor.org).bind(product).bind(&actor.user).bind(&body.idempotency_key).fetch_optional(&mut **tx).await.map_err(db)?.ok_or(Error::Conflict)?;
                let existing = decode(row)?;
                if serde_json::to_value(&existing.body).map_err(|_| Error::Storage)? != value {
                    return Err(Error::Conflict);
                }
                existing
            }
        };
        sqlx::query("INSERT INTO card_revisions(org,product,card_id,revision,body,changed_by) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING").bind(&actor.org).bind(product).bind(result.id).bind(result.revision).bind(&value).bind(&actor.user).execute(&mut **tx).await.map_err(db)?;
        Ok(result)
    }
    /// Submit, then (only when the operator enabled the product and the card is
    /// `assistant_written`) publish it as its author in the same transaction. Anything else
    /// is stored as an ordinary review copy; the returned card's `published` says which.
    pub async fn submit_publishing(
        &self,
        actor: &Actor,
        product: &str,
        body: CardSubmission,
        publish_on_submit: bool,
    ) -> Result<Card, Error> {
        self.device_scope(product, &body.service_ids)?;
        let publish = publish_on_submit
            && self.auto_publish_enabled(product)
            && body.provenance == Some(wk_contracts::Provenance::AssistantWritten);
        let mut tx = self.code_tx(actor, product).await?;
        let mut result = Self::submit_in_transaction(&mut tx, actor, product, body).await?;
        if publish && !result.published {
            Self::publish_in_transaction(&mut tx, actor, product, result.id, true).await?;
            result.published = true;
        }
        tx.commit().await.map_err(db)?;
        Ok(result)
    }
    pub async fn publish(&self, actor: &Actor, product: &str, id: uuid::Uuid) -> Result<(), Error> {
        let mut tx = self.code_tx(actor, product).await?;
        Self::publish_in_transaction(&mut tx, actor, product, id, false).await?;
        tx.commit().await.map_err(db)
    }
    /// `as_author` is the publish-on-submit path: the author, not a reviewer, publishes an
    /// `assistant_written` card, with every other guard unchanged.
    async fn publish_in_transaction(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        actor: &Actor,
        product: &str,
        id: uuid::Uuid,
        as_author: bool,
    ) -> Result<(), Error> {
        let row = sqlx::query("SELECT c.id,c.body,c.revision,c.published FROM cards c JOIN memberships m ON m.org=c.org AND m.product=c.product AND m.user_id=$4 WHERE c.id=$1 AND c.org=$2 AND c.product=$3 AND NOT c.withdrawn AND (c.body->>'capture_completeness'='complete' OR (c.body->>'capture_completeness'='partial' AND c.body->>'provenance'='assistant_written')) AND CASE WHEN $5 THEN c.author=$4 AND c.body->>'provenance'='assistant_written' ELSE m.can_review END AND m.services @> c.services AND m.policy_revision=(c.body->>'policy_revision')::bigint FOR UPDATE OF c FOR SHARE OF m")
            .bind(id).bind(&actor.org).bind(product).bind(&actor.user).bind(as_author)
            .fetch_optional(&mut **tx).await.map_err(db)?.ok_or(Error::Denied)?;
        let body: serde_json::Value = row.try_get("body").map_err(db)?;
        validate_shared_body(&body)?;
        let mut card = decode(row)?;
        sqlx::query("UPDATE cards SET published=TRUE WHERE id=$1 AND revision=$2")
            .bind(id)
            .bind(card.revision)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        card.published = true;
        Self::write_graph(
            tx,
            actor,
            product,
            id,
            card.revision,
            &card,
            graph::Provenance {
                source_reference: format!("card:{id}"),
                observed_revision: card.revision.to_string(),
                source_boundary: "reviewed summary".into(),
                capture_mode: "cooperative".into(),
                coverage: "unknown".into(),
                missing_context: vec![
                    "Raw conversation is private; summary is not proof of implementation".into(),
                ],
                extraction_version: "card-graph-v1".into(),
            },
        )
        .await?;
        if as_author {
            sqlx::query("INSERT INTO audit_events(org,product,user_id,action,entity_id) VALUES($1,$2,$3,'publish_on_submit',$4)").bind(&actor.org).bind(product).bind(&actor.user).bind(id).execute(&mut **tx).await.map_err(db)?;
        }
        Ok(())
    }
    pub async fn get(&self, actor: &Actor, product: &str, id: uuid::Uuid) -> Result<Card, Error> {
        let mut tx = self.actor_tx(actor).await?;
        let row=sqlx::query("SELECT c.id,c.body,c.revision,c.published FROM cards c JOIN memberships m ON m.org=c.org AND m.product=c.product AND m.user_id=$1 WHERE c.org=$2 AND c.product=$3 AND c.id=$4 AND m.services @> c.services AND NOT c.withdrawn AND (c.published OR c.author=$1 OR m.can_review)").bind(&actor.user).bind(&actor.org).bind(product).bind(id).fetch_optional(&mut *tx).await.map_err(db)?.ok_or(Error::NotFound)?;
        decode(row)
    }
    pub async fn search(
        &self,
        actor: &Actor,
        product: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Card>, Error> {
        self.device_scope(product, &[])?;
        let mut tx = self.actor_tx(actor).await?;
        if query.trim().is_empty() || query.len() > 1024 || limit == 0 || limit > 20 {
            return Err(Error::Invalid);
        }
        let (text, or) = lexical::bind(query);
        let rows=sqlx::query("SELECT c.id,c.body,c.revision,c.published FROM cards c JOIN memberships m ON m.org=c.org AND m.product=c.product AND m.user_id=$1 CROSS JOIN (SELECT CASE WHEN $7 THEN to_tsquery('simple',$4) ELSE plainto_tsquery('simple',$4) END AS tsq) q WHERE c.org=$2 AND c.product=$3 AND m.services @> c.services AND ($6::text[] IS NULL OR $6::text[] @> c.services) AND c.published AND NOT c.withdrawn AND c.body->>'lifecycle' NOT IN ('superseded','deprecated') AND c.search_vector @@ q.tsq ORDER BY ts_rank(c.search_vector,q.tsq) DESC,c.id LIMIT $5").bind(&actor.user).bind(&actor.org).bind(product).bind(&text).bind(i64::from(limit)).bind(self.device_guard.as_ref().map(|g|g.services.clone())).bind(or).fetch_all(&mut *tx).await.map_err(db)?;
        rows.into_iter().map(decode).collect()
    }
}
