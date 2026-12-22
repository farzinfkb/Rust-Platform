//! `AccountDataPort` for the inbox: a deleted account keeps no notifications.
//! Their params and staff messages can hold personal data, and nobody else's records point at them.

use async_trait::async_trait;
use ports::account::AccountDataPort;
use ports::{PgConnection, PortError, Uuid};

/// Erases a deleted account's inbox: its notifications (staff messages included) and which
/// broadcasts it read. It also remembers the user's id, so that an event handled later (a retried
/// job) stores nothing for the account. An account erased without this port is not remembered;
/// calling `anonymise` for it again is harmless and makes up for it.
///
/// Stateless: works inside the caller's connection. The app registers it with the account deletion,
/// next to the other modules' ports.
///
/// A broadcast's `read_count` keeps counting the erased reader: it is a total, not personal data.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccountDataService;

#[async_trait]
impl AccountDataPort for AccountDataService {
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        crate::erased::mark(&mut *conn, user).await?;
        for sql in [
            "DELETE FROM inbox.notifications WHERE user_id = $1",
            "DELETE FROM inbox.broadcast_reads WHERE user_id = $1",
        ] {
            sqlx::query(sql).bind(user).execute(&mut *conn).await?;
        }
        Ok(())
    }
}
