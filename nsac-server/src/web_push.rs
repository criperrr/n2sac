//! W3C Web Push client (RFC 8030 + RFC 8291 `aes128gcm` + RFC 8292 VAPID ES256
//! + WebKit Declarative Web Push `"web_push": 8030`).
//!
//! Pure-Rust cryptography (`p256`, `hkdf`, `aes-gcm`, `sha2`) with zero OpenSSL dependency.

use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use rand::Rng;
use serde::Serialize;
use sha2::Sha256;
use url::Url;
use zeroize::Zeroizing;

use crate::error::ServerError;
use crate::fcm::StudentGradeHighlight;

const DEFAULT_WEB_PUSH_TIMEOUT_SECS: u64 = 10;
const VAPID_TOKEN_TTL_SECS: i64 = 12 * 3600;
/// Maximum UTF-8 JSON plaintext before `aes128gcm` encryption (+103 bytes overhead -> <= 3903 <= 4096).
const MAX_PLAINTEXT_BYTES: usize = 3_800;
const MAX_HIGHLIGHTS_IN_WEB_PUSH: usize = 8;
const MAX_INLINE_GRADE_PREVIEW: usize = 3;
const AES128GCM_RECORD_SIZE: u32 = 4096;

#[derive(Clone)]
pub struct WebPushConfig {
    pub enabled: bool,
    pub vapid_public_key: Option<String>,
    pub vapid_private_key: Option<Zeroizing<String>>,
    pub vapid_subject: Option<String>,
    pub public_origin: String,
    /// Only enabled in unit/integration tests so `wiremock` loopback endpoints are accepted.
    pub allow_insecure_test_endpoints: bool,
}

impl WebPushConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            vapid_public_key: None,
            vapid_private_key: None,
            vapid_subject: None,
            public_origin: "https://notebook-server.tailddd6bf.ts.net".to_string(),
            allow_insecure_test_endpoints: false,
        }
    }
}

impl fmt::Debug for WebPushConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebPushConfig")
            .field("enabled", &self.enabled)
            .field("vapid_public_key", &self.vapid_public_key)
            .field(
                "vapid_private_key",
                &self.vapid_private_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("vapid_subject", &self.vapid_subject)
            .field("public_origin", &self.public_origin)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebPushUrgency {
    VeryLow,
    Low,
    Normal,
    High,
}

impl WebPushUrgency {
    pub const fn as_header_value(self) -> &'static str {
        match self {
            Self::VeryLow => "very-low",
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebPushDeliveryOutcome {
    Delivered { status: u16 },
    /// Permanent invalidation (`404 Not Found`, `410 Gone`, or `403` VAPID mismatch) — delete from DB.
    Gone { status: u16 },
    TransientFailure { status: u16, detail: String },
    Disabled,
}

#[derive(Debug, Clone)]
pub struct WebPushTarget<'a> {
    pub endpoint: &'a str,
    pub p256dh: &'a str,
    pub auth: &'a str,
    pub supports_declarative: bool,
}

#[derive(Debug, Serialize)]
struct DeclarativePushEnvelope<D: Serialize> {
    web_push: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_badge: Option<String>,
    notification: DeclarativeNotification<D>,
}

#[derive(Debug, Serialize)]
struct DeclarativeNotification<D: Serialize> {
    title: String,
    body: String,
    lang: &'static str,
    dir: &'static str,
    navigate: String,
    icon: String,
    badge: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    renotify: bool,
    silent: bool,
    data: D,
}

#[derive(Debug, Serialize)]
struct WebPushGradeData<'a> {
    kind: &'static str,
    class_code: &'a str,
    subjects: String,
    bimesters: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    primary_subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_bimester: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_grade: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_class_avg: Option<f64>,
    highlights: Vec<StudentGradeHighlight>,
}

#[derive(Debug, Serialize)]
struct WebPushAnnouncementData<'a> {
    kind: &'static str,
    class_code: &'a str,
    announcement_id: i64,
    author_label: &'a str,
    category: &'a str,
}

#[derive(Debug, Serialize)]
struct WebPushRoomChatData<'a> {
    kind: &'static str,
    class_code: &'a str,
    channel_kind: &'a str,
    message_id: i64,
    sender_label: &'a str,
}

#[derive(Debug, Serialize)]
struct WebPushRepresentativeVoteData<'a> {
    kind: &'static str,
    class_code: &'a str,
    voter_id: i64,
    voter_label: &'a str,
    total_votes: i64,
    quorum: i64,
}

#[derive(Debug, Serialize)]
struct WebPushSocialData<'a> {
    kind: &'a str,
    actor_id: i64,
    actor_label: &'a str,
}

#[derive(Debug, Serialize)]
struct WebPushTestData {
    kind: &'static str,
}

#[derive(Clone)]
pub struct WebPushClient {
    config: WebPushConfig,
    http: reqwest::Client,
    signing_key: Option<SigningKey>,
    vapid_public_key_b64: Option<String>,
}

impl fmt::Debug for WebPushClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebPushClient")
            .field("config", &self.config)
            .field("ready", &self.is_enabled())
            .finish()
    }
}

impl WebPushClient {
    pub fn new(config: WebPushConfig) -> Result<Self, ServerError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(DEFAULT_WEB_PUSH_TIMEOUT_SECS))
            .build()
            .map_err(|err| {
                ServerError::internal(format!("Failed to build Web Push HTTP client: {err}"))
            })?;

        let (signing_key, vapid_public_key_b64) = if config.enabled {
            let raw_priv = config.vapid_private_key.as_deref().ok_or_else(|| {
                ServerError::internal("WEB_PUSH_ENABLED=true requires VAPID_PRIVATE_KEY")
            })?;
            let priv_bytes = decode_base64url(raw_priv).map_err(|err| {
                ServerError::internal(format!("Invalid VAPID_PRIVATE_KEY base64url: {err}"))
            })?;
            let secret = SecretKey::from_slice(&priv_bytes).map_err(|err| {
                ServerError::internal(format!("Invalid VAPID_PRIVATE_KEY P-256 scalar: {err}"))
            })?;
            let derived_pub = secret.public_key().to_encoded_point(false);
            let derived_pub_b64 = URL_SAFE_NO_PAD.encode(derived_pub.as_bytes());

            if let Some(configured_pub) = config.vapid_public_key.as_deref()
                && configured_pub.trim() != derived_pub_b64
            {
                return Err(ServerError::internal(
                    "VAPID_PUBLIC_KEY does not match VAPID_PRIVATE_KEY",
                ));
            }
            if config.vapid_subject.as_deref().is_none_or(|s| s.trim().is_empty()) {
                return Err(ServerError::internal(
                    "WEB_PUSH_ENABLED=true requires VAPID_SUBJECT (mailto:... or https://...)",
                ));
            }
            (Some(SigningKey::from(&secret)), Some(derived_pub_b64))
        } else {
            (None, None)
        };

        Ok(Self {
            config,
            http,
            signing_key,
            vapid_public_key_b64,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled && self.signing_key.is_some() && self.vapid_public_key_b64.is_some()
    }

    pub fn vapid_public_key(&self) -> Option<&str> {
        if !self.is_enabled() {
            return None;
        }
        self.vapid_public_key_b64.as_deref()
    }

    pub fn allow_insecure_test_endpoints(&self) -> bool {
        self.config.allow_insecure_test_endpoints
    }

    fn icon_url(&self) -> String {
        format!("{}/icons/icon-192.png", self.config.public_origin.trim_end_matches('/'))
    }

    fn badge_url(&self) -> String {
        format!("{}/icons/badge-96-mono.png", self.config.public_origin.trim_end_matches('/'))
    }

    fn navigate_url(&self, path_and_query: &str) -> String {
        let base = self.config.public_origin.trim_end_matches('/');
        if path_and_query.starts_with('/') {
            format!("{base}{path_and_query}")
        } else {
            format!("{base}/{path_and_query}")
        }
    }

    pub async fn send_grade_notification_detailed(
        &self,
        target: &WebPushTarget<'_>,
        class_code: &str,
        subjects: &[String],
        bimesters: &[u8],
        highlights: &[StudentGradeHighlight],
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let subjects_joined = if subjects.is_empty() {
            highlights
                .first()
                .map(|h| h.subject.clone())
                .unwrap_or_else(|| "Boletim".to_string())
        } else {
            subjects.join(", ")
        };
        let bimesters_joined = if bimesters.is_empty() {
            highlights
                .first()
                .map(|h| h.bimester.to_string())
                .unwrap_or_else(|| "1".to_string())
        } else {
            bimesters
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };

        let (title, body) = format_grade_copy(class_code, &subjects_joined, &bimesters_joined, subjects, highlights);
        let primary = highlights.first();
        let primary_subject = primary
            .map(|h| h.subject.clone())
            .or_else(|| subjects.first().cloned())
            .unwrap_or_default();
        let primary_bimester = primary.map(|h| h.bimester).or_else(|| bimesters.first().copied());
        let primary_year = primary.map(|h| h.year);
        let primary_grade = primary.and_then(|h| h.personal_grade);
        let primary_class_avg = primary.and_then(|h| h.class_average);

        let nav_query = if !primary_subject.is_empty() {
            let mut serializer = url::form_urlencoded::Serializer::new(String::new());
            serializer.append_pair("push_open", "grade_update");
            serializer.append_pair("subject", &primary_subject);
            if let Some(bim) = primary_bimester {
                serializer.append_pair("bimester", &bim.to_string());
            }
            format!("/?{}", serializer.finish())
        } else {
            "/?push_open=grade_update".to_string()
        };

        let mut capped: Vec<StudentGradeHighlight> = highlights
            .iter()
            .take(MAX_HIGHLIGHTS_IN_WEB_PUSH)
            .cloned()
            .collect();

        // Enforce strict <= 3800-byte JSON budget (APNs / Firefox hard limit is 4096 bytes encrypted).
        let payload_bytes = loop {
            let envelope = DeclarativePushEnvelope {
                web_push: 8030,
                app_badge: Some(highlights.len().max(1).to_string()),
                notification: DeclarativeNotification {
                    title: title.clone(),
                    body: body.clone(),
                    lang: "pt-BR",
                    dir: "ltr",
                    navigate: self.navigate_url(&nav_query),
                    icon: self.icon_url(),
                    badge: self.badge_url(),
                    tag: Some("n2sac-grades".to_string()),
                    renotify: true,
                    silent: false,
                    data: WebPushGradeData {
                        kind: "grade_update",
                        class_code,
                        subjects: subjects_joined.clone(),
                        bimesters: bimesters_joined.clone(),
                        primary_subject: primary_subject.clone(),
                        primary_bimester,
                        primary_year,
                        primary_grade,
                        primary_class_avg,
                        highlights: capped.clone(),
                    },
                },
            };
            let bytes = serde_json::to_vec(&envelope).map_err(|err| {
                ServerError::internal(format!("Failed to serialize Web Push grade payload: {err}"))
            })?;
            if bytes.len() <= MAX_PLAINTEXT_BYTES || capped.is_empty() {
                break bytes;
            }
            capped.pop();
        };

        self.send_encrypted(
            target,
            &payload_bytes,
            86_400,
            WebPushUrgency::High,
            Some("n2sac-grades"),
            "grade_update",
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_announcement_notification(
        &self,
        target: &WebPushTarget<'_>,
        class_code: &str,
        announcement_id: i64,
        author_label: &str,
        category: &str,
        title: &str,
        body_preview: &str,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let notif_title = if title.trim().is_empty() {
            format!("Anúncio • {class_code}")
        } else {
            format!("{class_code}: {}", title.trim())
        };
        let notif_body = format!("{author_label}: {}", truncate_chars(body_preview, 220));
        let topic = sanitize_topic(&format!("ann-{announcement_id}"));

        let envelope = DeclarativePushEnvelope {
            web_push: 8030,
            app_badge: Some("1".to_string()),
            notification: DeclarativeNotification {
                title: notif_title,
                body: notif_body,
                lang: "pt-BR",
                dir: "ltr",
                navigate: self.navigate_url(&format!(
                    "/?push_open=class_announcement&announcement_id={announcement_id}"
                )),
                icon: self.icon_url(),
                badge: self.badge_url(),
                tag: Some(topic.clone()),
                renotify: true,
                silent: false,
                data: WebPushAnnouncementData {
                    kind: "class_announcement",
                    class_code,
                    announcement_id,
                    author_label,
                    category,
                },
            },
        };
        let payload_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ServerError::internal(format!("Failed to serialize Web Push announcement payload: {err}"))
        })?;

        self.send_encrypted(
            target,
            &payload_bytes,
            86_400,
            WebPushUrgency::High,
            Some(&topic),
            "class_announcement",
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_dev_announcement_notification(
        &self,
        target: &WebPushTarget<'_>,
        announcement_id: i64,
        author_label: &str,
        category: &str,
        title: &str,
        body_preview: &str,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let notif_title = if title.trim().is_empty() {
            "Novidade • n²sac Dev".to_string()
        } else {
            format!("n²sac Dev: {}", title.trim())
        };
        let notif_body = format!("{author_label}: {}", truncate_chars(body_preview, 220));
        let topic = sanitize_topic(&format!("dev-ann-{announcement_id}"));

        let envelope = DeclarativePushEnvelope {
            web_push: 8030,
            app_badge: Some("1".to_string()),
            notification: DeclarativeNotification {
                title: truncate_chars(&notif_title, 120),
                body: truncate_chars(&notif_body, 220),
                lang: "pt-BR",
                dir: "ltr",
                navigate: self.navigate_url(&format!(
                    "/?push_open=dev_announcement&announcement_id={announcement_id}"
                )),
                icon: self.icon_url(),
                badge: self.badge_url(),
                tag: Some(topic.clone()),
                renotify: true,
                silent: false,
                data: WebPushAnnouncementData {
                    kind: "dev_announcement",
                    class_code: "n²sac Dev",
                    announcement_id,
                    author_label,
                    category,
                },
            },
        };
        let payload_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ServerError::internal(format!(
                "Failed to serialize Web Push dev announcement payload: {err}"
            ))
        })?;

        self.send_encrypted(
            target,
            &payload_bytes,
            86_400,
            WebPushUrgency::High,
            Some(&topic),
            "dev_announcement",
        )
        .await
    }

    /// Dispatches a one-shot in-app survey invitation Web Push notification.
    pub async fn send_survey_invite_notification(
        &self,
        target: &WebPushTarget<'_>,
        survey_id: &str,
        title: &str,
        body: &str,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let topic = sanitize_topic(&format!("survey-{survey_id}"));
        let envelope = DeclarativePushEnvelope {
            web_push: 8030,
            app_badge: Some("1".to_string()),
            notification: DeclarativeNotification {
                title: truncate_chars(title, 120),
                body: truncate_chars(body, 220),
                lang: "pt-BR",
                dir: "ltr",
                navigate: self.navigate_url("/"),
                icon: self.icon_url(),
                badge: self.badge_url(),
                tag: Some(topic.clone()),
                renotify: false,
                silent: false,
                data: WebPushAnnouncementData {
                    kind: "survey_invite",
                    class_code: "n²sac",
                    announcement_id: 0,
                    author_label: "n²sac",
                    category: "survey",
                },
            },
        };
        let payload_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ServerError::internal(format!(
                "Failed to serialize Web Push survey invite payload: {err}"
            ))
        })?;

        self.send_encrypted(
            target,
            &payload_bytes,
            86_400,
            WebPushUrgency::High,
            Some(&topic),
            "survey_invite",
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_classroom_chat_notification(
        &self,
        target: &WebPushTarget<'_>,
        class_code: &str,
        channel_kind: &str,
        message_id: i64,
        sender_label: &str,
        preview: &str,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let is_off_topic = channel_kind == "off_topic";
        let (kind, notif_title, urgency) = if is_off_topic {
            (
                "room_offtopic",
                format!("Off-Topic • {class_code}"),
                WebPushUrgency::Low,
            )
        } else {
            (
                "room_chat",
                format!("Chat da Turma • {class_code}"),
                WebPushUrgency::Normal,
            )
        };
        let topic = sanitize_topic(&format!("room-{class_code}-{channel_kind}"));

        let envelope = DeclarativePushEnvelope {
            web_push: 8030,
            app_badge: None,
            notification: DeclarativeNotification {
                title: notif_title,
                body: format!("{sender_label}: {}", truncate_chars(preview, 220)),
                lang: "pt-BR",
                dir: "ltr",
                navigate: self.navigate_url(&format!(
                    "/?push_open={kind}&channel={channel_kind}"
                )),
                icon: self.icon_url(),
                badge: self.badge_url(),
                tag: Some(topic.clone()),
                renotify: !is_off_topic,
                silent: is_off_topic,
                data: WebPushRoomChatData {
                    kind,
                    class_code,
                    channel_kind,
                    message_id,
                    sender_label,
                },
            },
        };
        let payload_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ServerError::internal(format!("Failed to serialize Web Push room chat payload: {err}"))
        })?;

        self.send_encrypted(target, &payload_bytes, 3_600, urgency, Some(&topic), kind)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_social_notification(
        &self,
        target: &WebPushTarget<'_>,
        title: &str,
        body: &str,
        kind: &str,
        actor_id: i64,
        actor_label: &str,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let topic = sanitize_topic(&format!("{kind}-{actor_id}"));
        let envelope = DeclarativePushEnvelope {
            web_push: 8030,
            app_badge: Some("1".to_string()),
            notification: DeclarativeNotification {
                title: truncate_chars(title, 120),
                body: truncate_chars(body, 220),
                lang: "pt-BR",
                dir: "ltr",
                navigate: self.navigate_url(&format!(
                    "/?push_open={kind}&actor_id={actor_id}"
                )),
                icon: self.icon_url(),
                badge: self.badge_url(),
                tag: Some(topic.clone()),
                renotify: true,
                silent: false,
                data: WebPushSocialData {
                    kind,
                    actor_id,
                    actor_label,
                },
            },
        };
        let payload_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ServerError::internal(format!("Failed to serialize Web Push social payload: {err}"))
        })?;

        self.send_encrypted(
            target,
            &payload_bytes,
            3_600,
            WebPushUrgency::High,
            Some(&topic),
            kind,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_representative_vote_notification(
        &self,
        target: &WebPushTarget<'_>,
        class_code: &str,
        voter_id: i64,
        voter_label: &str,
        total_votes: i64,
        quorum: i64,
        is_representative: bool,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let title = if is_representative && total_votes == quorum {
            format!("Você foi eleito(a) representante da {class_code}!")
        } else {
            format!("Novo voto para representante • {class_code}")
        };
        let body = if is_representative {
            format!(
                "{voter_label} votou em você! Você está entre os representantes da {class_code} ({total_votes} votos)."
            )
        } else {
            format!(
                "{voter_label} votou em você na eleição da {class_code} ({total_votes}/{quorum} votos)."
            )
        };
        let topic = sanitize_topic(&format!("rep-vote-{class_code}-{voter_id}"));
        let envelope = DeclarativePushEnvelope {
            web_push: 8030,
            app_badge: Some("1".to_string()),
            notification: DeclarativeNotification {
                title: truncate_chars(&title, 120),
                body: truncate_chars(&body, 220),
                lang: "pt-BR",
                dir: "ltr",
                navigate: self.navigate_url("/?push_open=representative_vote"),
                icon: self.icon_url(),
                badge: self.badge_url(),
                tag: Some(topic.clone()),
                renotify: true,
                silent: false,
                data: WebPushRepresentativeVoteData {
                    kind: "representative_vote",
                    class_code,
                    voter_id,
                    voter_label,
                    total_votes,
                    quorum,
                },
            },
        };
        let payload_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ServerError::internal(format!(
                "Failed to serialize Web Push representative vote payload: {err}"
            ))
        })?;

        self.send_encrypted(
            target,
            &payload_bytes,
            3_600,
            WebPushUrgency::High,
            Some(&topic),
            "representative_vote",
        )
        .await
    }

    pub async fn send_test_notification(
        &self,
        target: &WebPushTarget<'_>,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let envelope = DeclarativePushEnvelope {
            web_push: 8030,
            app_badge: None,
            notification: DeclarativeNotification {
                title: "Notificações ativadas no n²sac!".to_string(),
                body: "Tudo certo — você receberá avisos de novas notas, anúncios e mensagens neste aparelho.".to_string(),
                lang: "pt-BR",
                dir: "ltr",
                navigate: self.navigate_url("/?push_open=test"),
                icon: self.icon_url(),
                badge: self.badge_url(),
                tag: Some("n2sac-test".to_string()),
                renotify: true,
                silent: false,
                data: WebPushTestData { kind: "test" },
            },
        };
        let payload_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ServerError::internal(format!("Failed to serialize Web Push test payload: {err}"))
        })?;

        self.send_encrypted(
            target,
            &payload_bytes,
            300,
            WebPushUrgency::High,
            Some("n2sac-test"),
            "test",
        )
        .await
    }

    async fn send_encrypted(
        &self,
        target: &WebPushTarget<'_>,
        plaintext: &[u8],
        ttl_secs: u32,
        urgency: WebPushUrgency,
        topic: Option<&str>,
        log_context: &str,
    ) -> Result<WebPushDeliveryOutcome, ServerError> {
        let (Some(signing_key), Some(public_key_b64), Some(subject)) = (
            self.signing_key.as_ref(),
            self.vapid_public_key_b64.as_deref(),
            self.config.vapid_subject.as_deref(),
        ) else {
            return Ok(WebPushDeliveryOutcome::Disabled);
        };

        let endpoint_url = match validate_web_push_endpoint(
            target.endpoint,
            self.config.allow_insecure_test_endpoints,
        ) {
            Ok(url) => url,
            Err(reason) => {
                tracing::warn!(
                    context = log_context,
                    reason = %reason,
                    "Rejected unsafe Web Push endpoint"
                );
                return Ok(WebPushDeliveryOutcome::Gone { status: 400 });
            }
        };

        let encrypted_body = match encrypt_aes128gcm(plaintext, target.p256dh, target.auth) {
            Ok(body) => body,
            Err(err) => {
                tracing::warn!(
                    context = log_context,
                    error = %err,
                    "Web Push payload encryption failed (corrupt subscription keys)"
                );
                return Ok(WebPushDeliveryOutcome::Gone { status: 400 });
            }
        };

        let audience = endpoint_origin(&endpoint_url);
        let vapid_header = build_vapid_authorization(
            signing_key,
            public_key_b64,
            &audience,
            subject,
            Utc::now().timestamp(),
        )?;

        // RFC 8291 requires `Content-Type: application/octet-stream` for `aes128gcm`
        // encrypted payloads. WebKit Declarative Web Push inspects the decrypted JSON
        // for `"web_push": 8030` directly (dropped `application/notification+json`).
        let mut req = self
            .http
            .post(endpoint_url.as_str())
            .header("Authorization", vapid_header)
            .header("Content-Encoding", "aes128gcm")
            .header("Content-Type", "application/octet-stream")
            .header("TTL", ttl_secs.to_string())
            .header("Urgency", urgency.as_header_value());

        if let Some(raw_topic) = topic {
            let clean = sanitize_topic(raw_topic);
            if !clean.is_empty() {
                req = req.header("Topic", clean);
            }
        }

        let response = match req.body(encrypted_body).send().await {
            Ok(resp) => resp,
            Err(err) => {
                let detail = format!("Web Push HTTP request error: {err}");
                tracing::warn!(
                    context = log_context,
                    host = endpoint_url.host_str().unwrap_or("unknown"),
                    error = %err,
                    "Web Push HTTP delivery request failed"
                );
                return Ok(WebPushDeliveryOutcome::TransientFailure { status: 0, detail });
            }
        };

        let status = response.status().as_u16();
        let body_text = response.text().await.unwrap_or_default();

        if (200..=299).contains(&status) {
            tracing::info!(
                context = log_context,
                host = endpoint_url.host_str().unwrap_or("unknown"),
                status = status,
                declarative = target.supports_declarative,
                "Web Push notification accepted by push service"
            );
            return Ok(WebPushDeliveryOutcome::Delivered { status });
        }

        if status == 404 || status == 410 || status == 403 {
            tracing::info!(
                context = log_context,
                host = endpoint_url.host_str().unwrap_or("unknown"),
                status = status,
                detail = %truncate_chars(&body_text, 200),
                "Web Push subscription permanently invalidated by push service"
            );
            return Ok(WebPushDeliveryOutcome::Gone { status });
        }

        let detail = truncate_chars(body_text.trim(), 240);
        tracing::warn!(
            context = log_context,
            host = endpoint_url.host_str().unwrap_or("unknown"),
            status = status,
            detail = %detail,
            "Web Push delivery returned non-2xx transient status"
        );
        Ok(WebPushDeliveryOutcome::TransientFailure { status, detail })
    }
}

/// Validates a client-supplied Web Push endpoint URL against SSRF attacks.
pub fn validate_web_push_endpoint(
    raw: &str,
    allow_insecure_test_endpoints: bool,
) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("Endpoint URL must be between 1 and 2048 characters".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|_| "Invalid endpoint URL".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Endpoint URL must not contain credentials".to_string());
    }

    if allow_insecure_test_endpoints
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return Ok(parsed);
    }

    if parsed.scheme() != "https" {
        return Err("Endpoint URL must use https://".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "Endpoint URL missing host".to_string())?
        .to_ascii_lowercase();

    if host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".ts.net")
    {
        return Err("Private/local endpoint hosts are not allowed".to_string());
    }

    if let Ok(ip) = host.trim_matches(&['[', ']'][..]).parse::<IpAddr>()
        && is_non_public_ip(ip)
    {
        return Err("Non-public IP endpoints are not allowed".to_string());
    }

    Ok(parsed)
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                // Carrier-Grade NAT / Tailscale (100.64.0.0/10)
                || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Validates that `p256dh` is a valid uncompressed 65-byte P-256 public key and `auth` is 16 bytes.
pub fn validate_subscription_keys(p256dh_b64: &str, auth_b64: &str) -> Result<(), String> {
    let p256dh_bytes = decode_base64url(p256dh_b64).map_err(|_| "Invalid p256dh base64url")?;
    if p256dh_bytes.len() != 65 || p256dh_bytes[0] != 0x04 {
        return Err("p256dh must be a 65-byte uncompressed P-256 public key".to_string());
    }
    PublicKey::from_sec1_bytes(&p256dh_bytes).map_err(|_| "Invalid P-256 public key point")?;

    let auth_bytes = decode_base64url(auth_b64).map_err(|_| "Invalid auth base64url")?;
    if auth_bytes.len() != 16 {
        return Err("auth secret must be 16 bytes".to_string());
    }
    Ok(())
}

/// RFC 8291 (`aes128gcm`) payload encryption using random ephemeral P-256 key and random 16-byte salt.
pub fn encrypt_aes128gcm(
    plaintext: &[u8],
    ua_public_b64: &str,
    auth_secret_b64: &str,
) -> Result<Vec<u8>, String> {
    let mut rng = rand::rng();
    let mut salt = [0u8; 16];
    rng.fill_bytes(&mut salt);

    let mut priv_scalar = [0u8; 32];
    let as_secret = loop {
        rng.fill_bytes(&mut priv_scalar);
        if let Ok(key) = SecretKey::from_slice(&priv_scalar) {
            break key;
        }
    };

    encrypt_aes128gcm_with_params(plaintext, ua_public_b64, auth_secret_b64, &as_secret, &salt)
}

/// Deterministic RFC 8291 (`aes128gcm`) encryption (exposed for RFC 8291 Appendix A test vector verification).
pub fn encrypt_aes128gcm_with_params(
    plaintext: &[u8],
    ua_public_b64: &str,
    auth_secret_b64: &str,
    as_secret: &SecretKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, String> {
    let ua_pub_bytes = decode_base64url(ua_public_b64).map_err(|e| format!("p256dh decode: {e}"))?;
    let auth_bytes = decode_base64url(auth_secret_b64).map_err(|e| format!("auth decode: {e}"))?;
    if auth_bytes.len() != 16 {
        return Err("auth secret must be 16 bytes".to_string());
    }

    let ua_public =
        PublicKey::from_sec1_bytes(&ua_pub_bytes).map_err(|e| format!("ua_public parse: {e}"))?;
    let ua_uncompressed = ua_public.to_encoded_point(false);
    let as_uncompressed = as_secret.public_key().to_encoded_point(false);

    let shared_secret = diffie_hellman(as_secret.to_nonzero_scalar(), ua_public.as_affine());

    // Step 1: PRK_key = HKDF-Extract(auth_secret, ecdh_secret)
    //         IKM     = HKDF-Expand(PRK_key, "WebPush: info\0" || ua_public || as_public, 32)
    let hk_key = Hkdf::<Sha256>::new(Some(&auth_bytes), shared_secret.raw_secret_bytes());
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(ua_uncompressed.as_bytes());
    key_info.extend_from_slice(as_uncompressed.as_bytes());

    let mut ikm = [0u8; 32];
    hk_key
        .expand(&key_info, &mut ikm)
        .map_err(|_| "HKDF expand IKM failed")?;

    // Step 2: PRK = HKDF-Extract(salt, IKM)
    let hk_prk = Hkdf::<Sha256>::new(Some(salt), &ikm);

    let mut cek = [0u8; 16];
    hk_prk
        .expand(b"Content-Encoding: aes128gcm\x00", &mut cek)
        .map_err(|_| "HKDF expand CEK failed")?;

    let mut nonce_bytes = [0u8; 12];
    hk_prk
        .expand(b"Content-Encoding: nonce\x00", &mut nonce_bytes)
        .map_err(|_| "HKDF expand NONCE failed")?;

    // Single-record payload: plaintext || 0x02 (RFC 8188 final record delimiter)
    let mut padded = Vec::with_capacity(plaintext.len() + 1);
    padded.extend_from_slice(plaintext);
    padded.push(0x02);

    let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|_| "AES-128-GCM init failed")?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), padded.as_slice())
        .map_err(|_| "AES-128-GCM encrypt failed")?;

    // RFC 8188 header: salt (16) || rs (4 BE) || idlen (1 = 65) || as_public (65)
    let as_pub_bytes = as_uncompressed.as_bytes();
    let mut body = Vec::with_capacity(16 + 4 + 1 + as_pub_bytes.len() + ciphertext.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&AES128GCM_RECORD_SIZE.to_be_bytes());
    body.push(as_pub_bytes.len() as u8);
    body.extend_from_slice(as_pub_bytes);
    body.extend_from_slice(&ciphertext);

    Ok(body)
}

/// Builds RFC 8292 `Authorization: vapid t=<jwt>, k=<pub>` header signed with ES256 (P-256).
pub fn build_vapid_authorization(
    signing_key: &SigningKey,
    public_key_b64: &str,
    audience: &str,
    subject: &str,
    now_unix: i64,
) -> Result<String, ServerError> {
    #[derive(Serialize)]
    struct VapidClaims<'a> {
        aud: &'a str,
        exp: i64,
        sub: &'a str,
    }

    let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = VapidClaims {
        aud: audience,
        exp: now_unix.saturating_add(VAPID_TOKEN_TTL_SECS),
        sub: subject,
    };
    let claims_json = serde_json::to_vec(&claims)
        .map_err(|err| ServerError::internal(format!("Failed to serialize VAPID claims: {err}")))?;
    let claims_b64 = URL_SAFE_NO_PAD.encode(&claims_json);

    let signing_input = format!("{header_b64}.{claims_b64}");
    let signature: Signature = signing_key.sign(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(signature.to_bytes());

    Ok(format!("vapid t={signing_input}.{sig_b64}, k={public_key_b64}"))
}

fn endpoint_origin(url: &Url) -> String {
    match url.port() {
        Some(port) => format!("{}://{}:{port}", url.scheme(), url.host_str().unwrap_or("")),
        None => format!("{}://{}", url.scheme(), url.host_str().unwrap_or("")),
    }
}

/// Sanitizes a Web Push `Topic` header to strictly `[A-Za-z0-9_-]` max 32 chars
/// (prevents `400 BadWebPushTopic` on Apple `web.push.apple.com`).
pub fn sanitize_topic(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect()
}

fn decode_base64url(raw: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let trimmed = raw.trim().trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed)
}

fn format_grade_br(value: f64) -> String {
    format!("{value:.1}").replace('.', ",")
}

fn format_signed_grade_br(delta: f64) -> String {
    let sign = if delta >= 0.0 { "+" } else { "-" };
    format!("{sign}{:.1}", delta.abs()).replace('.', ",")
}

fn format_grade_copy(
    class_code: &str,
    subjects_joined: &str,
    bimesters_joined: &str,
    subjects: &[String],
    highlights: &[StudentGradeHighlight],
) -> (String, String) {
    match highlights {
        [single] => {
            let title = match single.personal_grade {
                Some(g) => format!("Nova nota em {}: {}", single.subject, format_grade_br(g)),
                None => format!("Nova nota em {} ({}º Bim)", single.subject, single.bimester),
            };
            let mut parts = vec![format!("{}º Bim", single.bimester)];
            if let (Some(g), Some(avg)) = (single.personal_grade, single.class_average) {
                parts.push(format!(
                    "Sala: {} ({})",
                    format_grade_br(avg),
                    format_signed_grade_br(g - avg)
                ));
            } else if let Some(avg) = single.class_average {
                parts.push(format!("Média sala: {}", format_grade_br(avg)));
            }
            if let (Some(g), Some(prev)) = (single.personal_grade, single.previous_grade) {
                parts.push(format!("Evolução: {}", format_signed_grade_br(g - prev)));
            }
            if parts.len() == 1 {
                parts.push(format!("Turma {class_code} • Toque para ver detalhes"));
            }
            (title, parts.join(" • "))
        }
        many if many.len() >= 2 && many.len() <= MAX_INLINE_GRADE_PREVIEW => {
            let title = format!("{} novas notas lançadas ({class_code})", many.len());
            let preview: Vec<String> = many
                .iter()
                .map(|h| match h.personal_grade {
                    Some(g) => format!("{}: {} ({}ºB)", h.subject, format_grade_br(g), h.bimester),
                    None => format!("{} ({}ºB)", h.subject, h.bimester),
                })
                .collect();
            (title, preview.join(" • "))
        }
        many if many.len() > MAX_INLINE_GRADE_PREVIEW => (
            format!("Múltiplas novas notas saíram ({})", many.len()),
            format!(
                "Múltiplas notas novas saíram no boletim ({class_code}). Toque para ver o resumo completo."
            ),
        ),
        _ if subjects.len() > MAX_INLINE_GRADE_PREVIEW => (
            format!("Múltiplas novas notas saíram ({})", subjects.len()),
            format!(
                "Múltiplas notas novas saíram no boletim ({class_code}). Toque para ver o resumo completo."
            ),
        ),
        _ => (
            format!("Novas notas no NSAC ({class_code})"),
            format!("Notas atualizadas: {subjects_joined} ({bimesters_joined}º bimestre)"),
        ),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::VerifyingKey;
    use p256::ecdsa::signature::Verifier;

    /// Verifies our `aes128gcm` implementation byte-for-byte against the official
    /// RFC 8291 Section 5 (Appendix A) test vector!
    #[test]
    fn rfc8291_section5_test_vector_matches_exact_ciphertext() {
        let plaintext = b"When I grow up, I want to be a watermelon";
        let ua_public = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
        let auth_secret = "BTBZMqHH6r4Tts7J_aSIgg";
        let as_private_b64 = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
        let salt_b64 = "DGv6ra1nlYgDCS1FRnbzlw";

        let as_secret = SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(as_private_b64).unwrap()).unwrap();
        let salt_vec = URL_SAFE_NO_PAD.decode(salt_b64).unwrap();
        let salt: [u8; 16] = salt_vec.try_into().unwrap();

        let encrypted = encrypt_aes128gcm_with_params(plaintext, ua_public, auth_secret, &as_secret, &salt)
            .expect("encryption must succeed");

        let expected_b64 = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";
        let expected = URL_SAFE_NO_PAD.decode(expected_b64).unwrap();

        assert_eq!(encrypted, expected);
    }

    #[test]
    fn vapid_jwt_signature_verifies_with_es256() {
        let priv_bytes = [7u8; 32];
        let secret = SecretKey::from_slice(&priv_bytes).unwrap();
        let signing = SigningKey::from(&secret);
        let pub_b64 = URL_SAFE_NO_PAD.encode(secret.public_key().to_encoded_point(false).as_bytes());

        let header = build_vapid_authorization(
            &signing,
            &pub_b64,
            "https://web.push.apple.com",
            "mailto:contato@n2sac.cti.unesp.br",
            1_700_000_000,
        )
        .unwrap();

        assert!(header.starts_with("vapid t="));
        let rest = header.strip_prefix("vapid t=").unwrap();
        let (jwt, key_part) = rest.split_once(", k=").unwrap();
        assert_eq!(key_part, pub_b64);

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        let verifying = VerifyingKey::from(&signing);
        verifying.verify(signing_input.as_bytes(), &sig).unwrap();
    }

    #[test]
    fn endpoint_ssrf_validation_blocks_private_and_allows_push_services() {
        assert!(validate_web_push_endpoint("https://web.push.apple.com/QAbc123", false).is_ok());
        assert!(validate_web_push_endpoint("https://fcm.googleapis.com/fcm/send/abc", false).is_ok());
        assert!(validate_web_push_endpoint("https://updates.push.services.mozilla.com/wpush/v2/x", false).is_ok());
        assert!(validate_web_push_endpoint("http://127.0.0.1:8080/push", false).is_err());
        assert!(validate_web_push_endpoint("https://127.0.0.1/push", false).is_err());
        assert!(validate_web_push_endpoint("https://100.69.91.121/push", false).is_err());
        assert!(validate_web_push_endpoint("https://notebook-server.tailddd6bf.ts.net/push", false).is_err());
        assert!(validate_web_push_endpoint("https://192.168.1.1/push", false).is_err());
    }

    #[test]
    fn sanitize_topic_enforces_apple_rules() {
        let dirty = "chat 3C / off_topic: very long topic name exceeding 32 chars!";
        let clean = sanitize_topic(dirty);
        assert!(clean.len() <= 32);
        assert!(clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }
}
