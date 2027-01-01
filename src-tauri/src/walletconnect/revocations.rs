//! Independent of encrypted-wallet writes. A stale wallet backup must not
//! silently restore a removed topic, including across account and RPC scopes.
use super::now;
use crate::db::Pool;
use crate::eth::walletconnect::POLICY;
use alloy::primitives::keccak256;
use diesel::{
    prelude::*,
    sql_types::{Binary, Integer},
};
use walletconnect_core::SavedConnections;

const ERROR: &str = "Could not access the WalletConnect revocation journal";

pub(super) fn record<'a>(
    db: &Pool,
    topics: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    let mut connection = db.get().map_err(|_| ERROR)?;
    connection
        .transaction::<_, diesel::result::Error, _>(|connection| {
            for topic in topics {
                diesel::sql_query(
                    "INSERT OR IGNORE INTO walletconnect_revocations (digest) VALUES (?)",
                )
                .bind::<Binary, _>(keccak256(topic.as_bytes()).to_vec())
                .execute(connection)?;
            }
            Ok(())
        })
        .map_err(|_| ERROR.into())
}

pub(super) fn revoked(db: &Pool, topic: &str) -> Result<bool, String> {
    #[derive(QueryableByName)]
    struct Status {
        #[diesel(sql_type=Integer)]
        blocked: i32,
    }
    let mut connection = db.get().map_err(|_| ERROR)?;
    let state = diesel::sql_query(
        "SELECT EXISTS(SELECT 1 FROM walletconnect_revocations WHERE digest = ?) AS blocked",
    )
    .bind::<Binary, _>(keccak256(topic.as_bytes()).to_vec())
    .get_result::<Status>(&mut connection)
    .map_err(|_| ERROR)?;
    Ok(state.blocked != 0)
}

pub(super) fn filtered(db: &Pool, mut saved: SavedConnections) -> Result<SavedConnections, String> {
    saved.prune(&POLICY, now());
    let denied: Vec<_> = saved
        .topics()
        .map(|topic| Ok((topic.to_owned(), revoked(db, topic)?)))
        .collect::<Result<_, String>>()?;
    for (topic, blocked) in denied {
        if blocked {
            saved.disconnect(&topic);
        }
    }
    saved.prune(&POLICY, now());
    Ok(saved)
}
