use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nsac_server::fcm::StudentGradeHighlight;
use nsac_server::web_push::{
    WebPushClient, WebPushConfig, WebPushDeliveryOutcome, WebPushTarget,
};
use p256::SecretKey;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroize::Zeroizing;

fn test_web_push_client() -> WebPushClient {
    let priv_bytes = [42u8; 32];
    let secret = SecretKey::from_slice(&priv_bytes).expect("valid scalar");
    let pub_b64 = URL_SAFE_NO_PAD.encode(secret.public_key().to_encoded_point(false).as_bytes());
    let priv_b64 = URL_SAFE_NO_PAD.encode(priv_bytes);

    WebPushClient::new(WebPushConfig {
        enabled: true,
        vapid_public_key: Some(pub_b64),
        vapid_private_key: Some(Zeroizing::new(priv_b64)),
        vapid_subject: Some("mailto:test@n2sac.cti.unesp.br".to_string()),
        public_origin: "https://notebook-server.tailddd6bf.ts.net".to_string(),
        allow_insecure_test_endpoints: true,
    })
    .expect("valid web push client")
}

fn test_ua_keys() -> (String, String) {
    let ua_secret = SecretKey::from_slice(&[9u8; 32]).expect("valid ua scalar");
    let p256dh = URL_SAFE_NO_PAD.encode(ua_secret.public_key().to_encoded_point(false).as_bytes());
    let auth = URL_SAFE_NO_PAD.encode([11u8; 16]);
    (p256dh, auth)
}

#[tokio::test]
async fn web_push_delivers_declarative_encrypted_grade_notification_with_rfc_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/push/sub-1"))
        .and(header("Content-Encoding", "aes128gcm"))
        .and(header("Content-Type", "application/octet-stream"))
        .and(header("TTL", "86400"))
        .and(header("Urgency", "high"))
        .and(header("Topic", "n2sac-grades"))
        .and(header_exists("Authorization"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_web_push_client();
    let (p256dh, auth) = test_ua_keys();
    let endpoint = format!("{}/push/sub-1", server.uri());
    let target = WebPushTarget {
        endpoint: &endpoint,
        p256dh: &p256dh,
        auth: &auth,
        supports_declarative: true,
    };

    let highlights = vec![StudentGradeHighlight {
        subject: "Matemática".to_string(),
        bimester: 2,
        year: 2026,
        personal_grade: Some(9.5),
        class_average: Some(7.4),
        previous_grade: Some(8.5),
        recovery: false,
    }];

    let outcome = client
        .send_grade_notification_detailed(
            &target,
            "3C",
            &["Matemática".to_string()],
            &[2],
            &highlights,
        )
        .await
        .expect("delivery call succeeds");

    assert_eq!(outcome, WebPushDeliveryOutcome::Delivered { status: 201 });
}

#[tokio::test]
async fn web_push_returns_gone_on_410_for_automatic_cleanup() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/push/expired"))
        .respond_with(ResponseTemplate::new(410).set_body_string("Gone"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_web_push_client();
    let (p256dh, auth) = test_ua_keys();
    let endpoint = format!("{}/push/expired", server.uri());
    let target = WebPushTarget {
        endpoint: &endpoint,
        p256dh: &p256dh,
        auth: &auth,
        supports_declarative: false,
    };

    let outcome = client
        .send_test_notification(&target)
        .await
        .expect("delivery call succeeds");

    assert_eq!(outcome, WebPushDeliveryOutcome::Gone { status: 410 });
}

#[tokio::test]
async fn web_push_enforces_4kb_encrypted_budget_for_many_grades() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/push/many"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_web_push_client();
    let (p256dh, auth) = test_ua_keys();
    let endpoint = format!("{}/push/many", server.uri());
    let target = WebPushTarget {
        endpoint: &endpoint,
        p256dh: &p256dh,
        auth: &auth,
        supports_declarative: true,
    };

    let highlights: Vec<StudentGradeHighlight> = (0..25)
        .map(|i| StudentGradeHighlight {
            subject: format!("Disciplina Muito Longa de Engenharia e Tecnologia #{i}"),
            bimester: 4,
            year: 2026,
            personal_grade: Some(10.0),
            class_average: Some(7.5),
            previous_grade: Some(8.0),
            recovery: false,
        })
        .collect();

    let outcome = client
        .send_grade_notification_detailed(&target, "3C", &[], &[4], &highlights)
        .await
        .expect("delivery succeeds");
    assert_eq!(outcome, WebPushDeliveryOutcome::Delivered { status: 201 });

    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 1);
    assert!(
        received[0].body.len() <= 4096,
        "Encrypted body {} must not exceed APNs/RFC 8291 4096-byte limit",
        received[0].body.len()
    );
}
