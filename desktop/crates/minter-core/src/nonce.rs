use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use alloy_primitives::{Address, B256, Bytes};
use anyhow::Result;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::rpc::RpcClient;

type WalletNonces = HashMap<(u64, Address), Arc<AsyncMutex<WalletNonce>>>;

static NONCES: LazyLock<Mutex<WalletNonces>> = LazyLock::new(Mutex::default);

#[derive(Default)]
pub(crate) struct WalletNonce {
    next: u64,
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
    pub(crate) fn next_nonce(&self, pending: u64) -> u64 {
        pending.max(self.next)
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
        let hash = rpc.race_send(raw).await?;
        self.next = next;
        Ok(hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_send_does_not_advance_acknowledged_nonce_floor() {
        let mut wallet = WalletNonce { next: 8 };
        let rpc = RpcClient::new(vec![]);
        let nonce = wallet.next_nonce(7);
        assert_eq!(nonce, 8);
        assert!(wallet.broadcast(&rpc, nonce, &Bytes::new()).await.is_err());
        assert_eq!(wallet.next_nonce(7), 8);
        assert_eq!(wallet.next_nonce(9), 9);
    }
}
