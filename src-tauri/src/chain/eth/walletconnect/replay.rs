//! Persist only scoped digests. The UI handle changes on redelivery and must
//! never be part of the uniqueness key. A rejected preview consumes its ID too.
use crate::db::Pool;
use alloy::primitives::keccak256;
use diesel::{
    prelude::*,
    sql_types::{BigInt, Binary},
};

pub(super) fn reserve(
    db: &Pool,
    identity: impl serde::Serialize,
    expires_at: u32,
) -> Result<(), String> {
    let error = "Could not record WalletConnect replay protection";
    let digest = keccak256(serde_json::to_vec(&identity).map_err(|_| error)?);
    let mut connection = db.get().map_err(|_| error)?;
    let inserted = connection
        .transaction::<_, diesel::result::Error, _>(|connection| {
            diesel::sql_query("DELETE FROM walletconnect_replay WHERE expires_at <= ?")
                .bind::<BigInt, _>(i64::from(super::now()))
                .execute(connection)?;
            diesel::sql_query(
                "INSERT OR IGNORE INTO walletconnect_replay (digest, expires_at) VALUES (?, ?)",
            )
            .bind::<Binary, _>(digest.to_vec())
            .bind::<BigInt, _>(i64::from(expires_at))
            .execute(connection)
        })
        .map_err(|_| error)?;
    if inserted != 1 {
        return Err(
            "Duplicate WalletConnect request or login nonce. Request a new challenge.".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{now, tests::open_recovery_db};
    use super::*;
    #[test]
    fn replay_reservations_survive_restart_expire_and_fail_closed() {
        let path =
            std::env::temp_dir().join(format!("wc-replay-{}.sqlite", rand::random::<u128>()));
        let open = || open_recovery_db(path.to_str().unwrap());
        let db = open();
        let id = ("request", "topic", "1");
        reserve(&db, id, now() + 60).unwrap();
        reserve(&db, ("request", "topic", "2"), now() - 1).unwrap();
        drop(db);
        let db = open();
        assert!(reserve(&db, id, now() + 120).is_err());
        reserve(&db, ("request", "another", "1"), now() + 60).unwrap();
        reserve(&db, ("request", "topic", "2"), now() + 60).unwrap();
        diesel::sql_query("DROP TABLE walletconnect_replay")
            .execute(&mut db.get().unwrap())
            .unwrap();
        assert!(reserve(&db, ("request", "topic", "3"), now() + 60).is_err());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}
