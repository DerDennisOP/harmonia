// SPDX-License-Identifier: MIT

use std::future::ready;
use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt as _;
use tokio::time::timeout;

use harmonia_protocol::daemon::{
    DaemonResult, DaemonStore, FutureResultExt as _, HandshakeDaemonStore, ResultLog,
    wire::{logger::RawLogMessage, types::Operation},
};
use harmonia_protocol::de::NixRead as _;
use harmonia_protocol::ser::NixWrite as _;
use harmonia_protocol::types::TrustLevel;
use harmonia_protocol::version::{FEATURE_PREPARE_SANDBOX, FeatureSet};
use harmonia_store_path::StorePath;
use harmonia_store_remote::DaemonClient;

use crate::server::Builder;

use super::{TEST_TIMEOUT, raw_client_handshake, spawn_server};

fn drv_path() -> StorePath {
    StorePath::from_bytes(b"00000000000000000000000000000000-x.drv").unwrap()
}

#[derive(Debug, Clone, Default)]
struct PrepareSandboxStore {
    requests: Arc<Mutex<Vec<Option<StorePath>>>>,
}

impl HandshakeDaemonStore for PrepareSandboxStore {
    type Store = Self;

    fn handshake(self) -> impl ResultLog<Output = DaemonResult<Self::Store>> + Send {
        ready(Ok(self)).empty_logs()
    }
}

impl DaemonStore for PrepareSandboxStore {
    fn trust_level(&self) -> Option<TrustLevel> {
        None
    }

    fn prepare_sandbox<'a>(
        &'a mut self,
        drv_path: Option<&'a StorePath>,
    ) -> impl ResultLog<Output = DaemonResult<bool>> + Send + 'a {
        self.requests.lock().unwrap().push(drv_path.cloned());
        ready(Ok(drv_path.is_some())).empty_logs()
    }

    fn shutdown(&mut self) -> impl std::future::Future<Output = DaemonResult<()>> + Send + '_ {
        ready(Ok(()))
    }
}

#[tokio::test]
async fn client_requires_negotiated_feature() {
    timeout(TEST_TIMEOUT, async {
        let (client_side, server_side) = tokio::io::duplex(64 * 1024);
        let server = spawn_server(server_side);

        let (read, write) = tokio::io::split(client_side);
        let mut client = DaemonClient::builder()
            .connect(read, write)
            .await
            .expect("client handshake");
        assert!(!client.has_feature(FEATURE_PREPARE_SANDBOX));

        let err = client
            .prepare_sandbox(Some(&drv_path()))
            .await
            .expect_err("must fail without the negotiated feature");
        assert!(
            err.to_string().contains(FEATURE_PREPARE_SANDBOX),
            "unexpected error: {err}"
        );

        drop(client);
        server.await.expect("join").expect("server");
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn server_passes_optional_derivation_path_to_store() {
    timeout(TEST_TIMEOUT, async {
        let store = PrepareSandboxStore::default();
        let requests = store.requests.clone();
        let (client_side, server_side) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let (read, write) = tokio::io::split(server_side);
            Builder::new().serve_connection(read, write, store).await
        });

        let local: FeatureSet = [FEATURE_PREPARE_SANDBOX.to_owned()].into();
        let (mut reader, mut writer, _) = raw_client_handshake(client_side, local).await;

        for request in [Some(drv_path()), None] {
            writer
                .write_value(&Operation::PrepareSandbox)
                .await
                .unwrap();
            writer.write_value(&request).await.unwrap();
            writer.flush().await.unwrap();

            loop {
                match reader.read_value::<RawLogMessage>().await.unwrap() {
                    RawLogMessage::Last => break,
                    RawLogMessage::Error(err) => panic!("unexpected error: {:?}", err.msg),
                    _ => {}
                }
            }
            assert_eq!(
                reader.read_value::<bool>().await.unwrap(),
                request.is_some()
            );
        }
        assert_eq!(*requests.lock().unwrap(), [Some(drv_path()), None]);

        // Both halves must drop or the server never sees EOF.
        drop(reader);
        drop(writer);
        server.await.expect("join").expect("server");
    })
    .await
    .expect("test timed out");
}
