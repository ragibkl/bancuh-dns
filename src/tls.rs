use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use futures::StreamExt;
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls_acme::{
    AcmeConfig, AcmeState, CertType, KeyType, ResolvesServerCertAcme, UseChallenge,
    caches::DirCache,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// Skips all TLS certificate verification. Only for use with local test ACME servers (Pebble).
#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub async fn setup_tls(
    domain: String,
    email: String,
    acme_url: Option<String>,
    acme_cache_dir: String,
    acme_insecure: bool,
    tracker: &TaskTracker,
    token: CancellationToken,
) -> Arc<ResolvesServerCertAcme> {
    let base_config = if acme_insecure {
        tracing::warn!("ACME_INSECURE=true: TLS certificate verification disabled (Pebble mode)");
        let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerifier))
        .with_no_client_auth();

        AcmeConfig::new_with_client_config([domain.clone()], Arc::new(client_config))
    } else {
        AcmeConfig::new([domain.clone()])
    };

    let mut config = base_config
        .contact_push(format!("mailto:{email}"))
        .cache(DirCache::new(acme_cache_dir))
        // The library's default became P-384 in 0.16; P-256 is what we always
        // served, and its handshakes are cheaper.
        .certs([CertType::new(KeyType::EcdsaP256)])
        .challenge_type(UseChallenge::Http01);

    if let Some(url) = acme_url {
        config = config.directory(url);
    } else {
        config = config.directory_lets_encrypt(true);
    }

    let mut acme_state = AcmeState::new(config);
    let resolver = acme_state.resolver();
    let challenge_service = acme_state.http01_challenge_tower_service();

    // Spawn ACME polling task — drives cert issuance and renewal
    let cloned_token = token.clone();
    tracker.spawn(async move {
        loop {
            tokio::select! {
                event = acme_state.next() => {
                    match event {
                        Some(Ok(ok)) => tracing::info!("acme event: {ok:?}"),
                        Some(Err(err)) => tracing::warn!("acme error: {err}"),
                        None => {
                            tracing::error!("acme state stream ended unexpectedly");
                            cloned_token.cancel();
                            return;
                        }
                    }
                }
                _ = cloned_token.cancelled() => {
                    tracing::info!("acme task received cancel signal");
                    return;
                }
            }
        }
    });

    // Spawn HTTP-01 challenge server on port 80
    let cloned_token = token.clone();
    tracker.spawn(async move {
        let app =
            Router::new().route_service("/.well-known/acme-challenge/{token}", challenge_service);

        let v4_addr = SocketAddr::from(([0, 0, 0, 0], 80));
        let v6_addr = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0], 80));

        let v4_listener = match crate::net::bind_tcp(v4_addr) {
            Ok(l) => l,
            Err(err) => {
                tracing::error!("acme http challenge server bind failed on {v4_addr}: {err}");
                cloned_token.cancel();
                return;
            }
        };
        let v6_listener = match crate::net::bind_tcp(v6_addr) {
            Ok(l) => l,
            Err(err) => {
                tracing::error!("acme http challenge server bind failed on {v6_addr}: {err}");
                cloned_token.cancel();
                return;
            }
        };
        tracing::info!("acme http challenge server listening on port 80");

        let v4_app = app.clone();
        let v4_shutdown = cloned_token.clone();
        let v4_handle = tokio::spawn(async move {
            if let Err(err) = axum::serve(v4_listener, v4_app)
                .with_graceful_shutdown(async move { v4_shutdown.cancelled().await })
                .await
            {
                tracing::error!("acme http challenge server (v4) error: {err}");
            }
        });

        let v6_shutdown = cloned_token.clone();
        let v6_handle = tokio::spawn(async move {
            if let Err(err) = axum::serve(v6_listener, app)
                .with_graceful_shutdown(async move { v6_shutdown.cancelled().await })
                .await
            {
                tracing::error!("acme http challenge server (v6) error: {err}");
            }
        });

        let _ = tokio::join!(v4_handle, v6_handle);
    });

    resolver
}
