use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use alloy_primitives::{Address, B256, Bytes};
use anyhow::{Result, ensure};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::rpc::RpcClient;

type WalletNonces = HashMap<(u64, Address), Arc<AsyncMutex<WalletNonce>>>;

static NONCES: LazyLock<Mutex<WalletNonces>> = LazyLock::new(Mutex::default);

#[derive(Default)]
pub(crate) struct WalletNonce {
    next: u64,
    unacknowledged: Option<u64>,
}

pub(crate) async fn lock(
    chain_id: u64,
    address: Address,
    dry_run: bool,
) -> OwnedMutexGuard<WalletNonce> {
    let wallet = if dry_run {
        Arc::default()
    } else {
        NONCES
            .lock()
            .expect("nonce registry poisoned")
            .entry((chain_id, address))
            .or_default()
            .clone()
    };
    wallet.lock_owned().await
}

impl WalletNonce {
    pub(crate) fn next_nonce(&mut self, pending: u64) -> Result<u64> {
        if let Some(nonce) = self.unacknowledged {
            ensure!(
                pending > nonce,
                "broadcast of nonce {nonce} was not acknowledged and the pending nonce has not advanced"
            );
            self.next = self.next.max(nonce + 1);
            self.unacknowledged = None;
        }
        Ok(pending.max(self.next))
    }

    pub(crate) async fn broadcast(
        &mut self,
        rpc: &RpcClient,
        nonce: u64,
        raw: &Bytes,
    ) -> Result<B256> {
        let next = nonce
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("nonce exhausted"))?;
        // An RPC error or cancellation does not prove the transaction never reached a node.
        self.unacknowledged = Some(nonce);
        let hash = rpc.race_send(raw).await?;
        self.next = next;
        self.unacknowledged = None;
        Ok(hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unacknowledged_nonce_is_not_reused_even_if_pending_later_goes_stale() {
        let mut wallet = WalletNonce {
            next: 7,
            unacknowledged: Some(7),
        };
        assert!(wallet.next_nonce(7).is_err());
        assert_eq!(wallet.next_nonce(8).unwrap(), 8);
        assert_eq!(wallet.next_nonce(7).unwrap(), 8);
    }
}
