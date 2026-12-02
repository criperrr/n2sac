use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};

use crate::db::ranking::AccountTagBadge;
use crate::error::ServerError;

const DEFAULT_PALETTE_STYLE: &str = "fidelity";

const ALLOWED_PALETTE_STYLES: &[&str] = &[
    "editorial",
    "tonalSpot",
    "expressive",
    "vibrant",
    "fidelity",
    "content",
    "neutral",
    "monochrome",
    "fruitSalad",
    "rainbow",
];

const ALLOWED_THEME_SOURCES: &[&str] = &["theme", "banner", "avatar"];

fn default_theme_v() -> u8 {
    1
}

fn default_one() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileThemePayload {
    #[serde(default = "default_theme_v")]
    pub v: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub seed_hex: String,
    pub palette_style: String,
    #[serde(default)]
    pub contrast_level: f32,
    #[serde(default = "default_one")]
    pub chroma_scale: f32,
    #[serde(default)]
    pub hue_shift: f32,
    #[serde(default)]
    pub tone_shift: f32,
    #[serde(default = "default_true")]
    pub harmonize_grades: bool,
}

fn clamp_finite(value: f32, min: f32, max: f32, default: f32) -> f32 {
    let clamped = if value.is_finite() {
        value.clamp(min, max)
    } else {
        default
    };
    if clamped == 0.0 { 0.0 } else { clamped }
}

/// Validates and normalizes a `#RRGGBB` hex color to uppercase.
pub fn sanitize_hex_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(format!("#{}", hex.to_ascii_uppercase()))
    } else {
        None
    }
}

/// Whitelists `theme_source` to `"theme" | "banner" | "avatar"`.
pub fn sanitize_theme_source(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_string();
    ALLOWED_THEME_SOURCES
        .contains(&trimmed.as_str())
        .then_some(trimmed)
}

/// Strictly validates and clamps a `ProfileThemePayload`. Returns `None` if `seed_hex` is invalid.
pub fn sanitize_profile_theme(raw: ProfileThemePayload) -> Option<ProfileThemePayload> {
    let seed_hex = sanitize_hex_color(&raw.seed_hex)?;
    let trimmed_style = raw.palette_style.trim();
    let palette_style = if ALLOWED_PALETTE_STYLES.contains(&trimmed_style) {
        trimmed_style.to_string()
    } else {
        DEFAULT_PALETTE_STYLE.to_string()
    };
    let name = raw
        .name
        .map(|s| s.trim().chars().take(32).collect::<String>().trim().to_string())
        .filter(|s| !s.is_empty());

    Some(ProfileThemePayload {
        v: 1,
        name,
        seed_hex,
        palette_style,
        contrast_level: clamp_finite(raw.contrast_level, -1.0, 1.0, 0.0),
        chroma_scale: clamp_finite(raw.chroma_scale, 0.2, 2.0, 1.0),
        hue_shift: clamp_finite(raw.hue_shift, -180.0, 180.0, 0.0),
        tone_shift: clamp_finite(raw.tone_shift, -20.0, 20.0, 0.0),
        harmonize_grades: raw.harmonize_grades,
    })
}

/// Synthesizes a backwards-compatible `fidelity` theme from a legacy `accent_hex`.
pub fn fallback_theme_from_accent(accent_hex: &str) -> Option<ProfileThemePayload> {
    let seed_hex = sanitize_hex_color(accent_hex)?;
    Some(ProfileThemePayload {
        v: 1,
        name: None,
        seed_hex,
        palette_style: DEFAULT_PALETTE_STYLE.to_string(),
        contrast_level: 0.0,
        chroma_scale: 1.0,
        hue_shift: 0.0,
        tone_shift: 0.0,
        harmonize_grades: true,
    })
}

/// Parses and sanitizes a JSONB value stored in `account_profiles.profile_theme_json`.
pub fn parse_stored_profile_theme(raw: Option<serde_json::Value>) -> Option<ProfileThemePayload> {
    let value = raw?;
    let parsed: ProfileThemePayload = serde_json::from_value(value).ok()?;
    sanitize_profile_theme(parsed)
}

/// Exposure flags of one account (`show_followers_list` and `show_following_list` default to `true`,
/// Instagram-style, while ranking/search flags default to `false` until opted in).
#[derive(Debug, Clone, Copy, FromRow)]
pub struct Visibility {
    pub opted_in: bool,
    pub hide_name: bool,
    pub show_avatar: bool,
    pub public_profile: bool,
    pub discoverable: bool,
    pub invisible: bool,
    pub show_followers_list: bool,
    pub show_following_list: bool,
}

impl Default for Visibility {
    fn default() -> Self {
        Self {
            opted_in: false,
            hide_name: false,
            show_avatar: false,
            public_profile: false,
            discoverable: false,
            invisible: false,
            show_followers_list: true,
            show_following_list: true,
        }
    }
}

impl Visibility {
    /// Shows the real name in the ranking.
    pub fn named_in_ranking(&self) -> bool {
        self.opted_in && !self.hide_name
    }

    /// Can be found by name/e-mail search: named in the ranking, or opted into being found.
    /// Invisible mode overrides everything.
    pub fn findable(&self) -> bool {
        !self.invisible && (self.named_in_ranking() || self.discoverable)
    }

    /// Profile page open to any logged-in student: everyone whose name is visible in the ranking
    /// automatically has an accessible profile; discoverable students outside the ranking need
    /// `public_profile`. Invisible mode overrides everything.
    pub fn profile_visible(&self) -> bool {
        !self.invisible && (self.named_in_ranking() || (self.discoverable && self.public_profile))
    }

    /// Photo visible to non-friends: only when the student explicitly enabled `show_avatar`,
    /// is not invisible, and is not hiding their name. Accepted friends may still view the avatar.
    pub fn avatar_visible(&self) -> bool {
        !self.invisible
            && self.show_avatar
            && !self.hide_name
            && (self.named_in_ranking() || self.profile_visible())
    }
}

pub async fn visibility(pool: &PgPool, account_id: i64) -> Result<Visibility, ServerError> {
    let row = sqlx::query_as::<_, Visibility>(
        r#"
        SELECT opted_in, hide_name, show_avatar, public_profile, discoverable, invisible,
               show_followers_list, show_following_list
        FROM account_ranking_preferences
        WHERE account_id = $1
        "#,
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or_default())
}

/// One findable student, as read for the search (filtered/ranked in Rust, accent-insensitive).
#[derive(FromRow)]
pub struct SearchCandidate {
    pub account_id: i64,
    pub nsac_email: String,
    pub class_code: Option<String>,
    pub ranking_display_name: Option<String>,
    pub opted_in: bool,
    pub hide_name: bool,
    pub show_avatar: bool,
    pub public_profile: bool,
    pub discoverable: bool,
    pub invisible: bool,
    pub avatar_version: Option<i64>,
    pub followers_count: i64,
    pub following_count: i64,
}

impl SearchCandidate {
    pub fn visibility(&self) -> Visibility {
        Visibility {
            opted_in: self.opted_in,
            hide_name: self.hide_name,
            show_avatar: self.show_avatar,
            public_profile: self.public_profile,
            discoverable: self.discoverable,
            invisible: self.invisible,
            ..Visibility::default()
        }
    }
}

/// Every student that may appear in search (the CTI has ~630 students, so this stays small).
pub async fn search_candidates(pool: &PgPool) -> Result<Vec<SearchCandidate>, ServerError> {
    Ok(sqlx::query_as::<_, SearchCandidate>(
        r#"
        SELECT
            a.id AS account_id,
            a.nsac_email,
            a.class_code,
            COALESCE(NULLIF(TRIM(rp.display_name), ''), NULLIF(TRIM(ap.display_name), '')) AS ranking_display_name,
            rp.opted_in, rp.hide_name, rp.show_avatar, rp.public_profile, rp.discoverable, rp.invisible,
            CASE WHEN ap.avatar_data_url IS NOT NULL
                 THEN EXTRACT(EPOCH FROM ap.updated_at)::bigint END AS avatar_version,
            COALESCE((SELECT COUNT(*)::bigint FROM social_follows sf WHERE sf.followee_id = a.id AND sf.status = 'accepted'), 0) AS followers_count,
            COALESCE((SELECT COUNT(*)::bigint FROM social_follows sf WHERE sf.follower_id = a.id AND sf.status = 'accepted'), 0) AS following_count
        FROM accounts a
        JOIN account_ranking_preferences rp ON rp.account_id = a.id
        LEFT JOIN account_profiles ap ON ap.account_id = a.id
        WHERE a.active = TRUE
          AND rp.invisible = FALSE
          AND ((rp.opted_in AND NOT rp.hide_name) OR rp.discoverable)
        "#,
    )
    .fetch_all(pool)
    .await?)
}

/// Which stored image of a profile to read.
#[derive(Debug, Clone, Copy)]
pub enum ProfileImage {
    Avatar,
    Banner,
}

#[derive(FromRow)]
pub struct StoredImage {
    pub data_url: String,
    pub version: i64,
}

pub async fn image(pool: &PgPool, account_id: i64, kind: ProfileImage) -> Result<Option<StoredImage>, ServerError> {
    let sql = match kind {
        ProfileImage::Avatar => {
            "SELECT avatar_data_url AS data_url, EXTRACT(EPOCH FROM updated_at)::bigint AS version
             FROM account_profiles WHERE account_id = $1 AND avatar_data_url IS NOT NULL"
        }
        ProfileImage::Banner => {
            "SELECT banner_data_url AS data_url, EXTRACT(EPOCH FROM updated_at)::bigint AS version
             FROM account_profiles WHERE account_id = $1 AND banner_data_url IS NOT NULL"
        }
    };
    Ok(sqlx::query_as::<_, StoredImage>(sql)
        .bind(account_id)
        .fetch_optional(pool)
        .await?)
}

#[derive(FromRow)]
pub struct OwnProfileRow {
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub accent_hex: Option<String>,
    pub avatar_data_url: Option<String>,
    pub banner_data_url: Option<String>,
    pub theme_enabled: bool,
    pub theme_source: Option<String>,
    pub profile_theme_json: Option<serde_json::Value>,
    pub allow_theme_copy: bool,
    pub theme_copies_count: i32,
}

pub struct UpsertOwnProfile {
    pub account_id: i64,
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub accent_hex: Option<String>,
    pub avatar_data_url: Option<String>,
    pub banner_data_url: Option<String>,
    pub theme_enabled: bool,
    pub theme_source: Option<String>,
    pub profile_theme_json: Option<serde_json::Value>,
    pub allow_theme_copy: bool,
}

pub async fn own_profile(pool: &PgPool, account_id: i64) -> Result<Option<OwnProfileRow>, ServerError> {
    Ok(sqlx::query_as::<_, OwnProfileRow>(
        r#"
        SELECT
            display_name,
            bio,
            accent_hex,
            avatar_data_url,
            banner_data_url,
            theme_enabled,
            theme_source,
            profile_theme_json,
            allow_theme_copy,
            theme_copies_count
        FROM account_profiles
        WHERE account_id = $1
        "#,
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?)
}

pub async fn upsert_own_profile(
    pool: &PgPool,
    params: UpsertOwnProfile,
) -> Result<OwnProfileRow, ServerError> {
    Ok(sqlx::query_as::<_, OwnProfileRow>(
        r#"
        INSERT INTO account_profiles (
            account_id,
            display_name,
            bio,
            accent_hex,
            avatar_data_url,
            banner_data_url,
            theme_enabled,
            theme_source,
            profile_theme_json,
            allow_theme_copy,
            updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW())
        ON CONFLICT (account_id) DO UPDATE SET
            display_name = EXCLUDED.display_name,
            bio = EXCLUDED.bio,
            accent_hex = EXCLUDED.accent_hex,
            avatar_data_url = EXCLUDED.avatar_data_url,
            banner_data_url = EXCLUDED.banner_data_url,
            theme_enabled = EXCLUDED.theme_enabled,
            theme_source = EXCLUDED.theme_source,
            profile_theme_json = EXCLUDED.profile_theme_json,
            allow_theme_copy = EXCLUDED.allow_theme_copy,
            updated_at = NOW()
        RETURNING
            display_name,
            bio,
            accent_hex,
            avatar_data_url,
            banner_data_url,
            theme_enabled,
            theme_source,
            profile_theme_json,
            allow_theme_copy,
            theme_copies_count
        "#,
    )
    .bind(params.account_id)
    .bind(params.display_name)
    .bind(params.bio)
    .bind(params.accent_hex)
    .bind(params.avatar_data_url)
    .bind(params.banner_data_url)
    .bind(params.theme_enabled)
    .bind(params.theme_source)
    .bind(params.profile_theme_json)
    .bind(params.allow_theme_copy)
    .fetch_one(pool)
    .await?)
}

#[derive(FromRow)]
pub struct PublicProfileRow {
    pub nsac_email: String,
    pub verified_official_name: Option<String>,
    pub class_code: Option<String>,
    pub ranking_display_name: Option<String>,
    pub hide_name: Option<bool>,
    pub bio: Option<String>,
    pub accent_hex: Option<String>,
    pub theme_enabled: bool,
    pub profile_theme_json: Option<serde_json::Value>,
    pub allow_theme_copy: bool,
    pub theme_copies_count: i32,
    pub has_avatar: bool,
    pub has_banner: bool,
    pub version: Option<i64>,
}

pub async fn public_profile(pool: &PgPool, account_id: i64) -> Result<Option<PublicProfileRow>, ServerError> {
    Ok(sqlx::query_as::<_, PublicProfileRow>(
        r#"
        SELECT
            a.nsac_email,
            a.verified_official_name,
            a.class_code,
            COALESCE(NULLIF(TRIM(rp.display_name), ''), NULLIF(TRIM(ap.display_name), '')) AS ranking_display_name,
            rp.hide_name,
            ap.bio,
            ap.accent_hex,
            COALESCE(ap.theme_enabled, FALSE) AS theme_enabled,
            ap.profile_theme_json,
            COALESCE(ap.allow_theme_copy, TRUE) AS allow_theme_copy,
            COALESCE(ap.theme_copies_count, 0) AS theme_copies_count,
            (ap.avatar_data_url IS NOT NULL) AS has_avatar,
            (ap.banner_data_url IS NOT NULL) AS has_banner,
            EXTRACT(EPOCH FROM ap.updated_at)::bigint AS version
        FROM accounts a
        LEFT JOIN account_ranking_preferences rp ON rp.account_id = a.id
        LEFT JOIN account_profiles ap ON ap.account_id = a.id
        WHERE a.id = $1 AND a.active = TRUE
        "#,
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await?)
}

#[derive(Debug, Clone, Copy, FromRow)]
pub struct ThemeCopyResult {
    pub copied: bool,
    pub theme_copies_count: i32,
}

/// Idempotently records that `copier_account_id` copied `owner_account_id`'s profile theme,
/// atomically incrementing `account_profiles.theme_copies_count` only when newly inserted.
pub async fn record_theme_copy(
    pool: &PgPool,
    owner_account_id: i64,
    copier_account_id: i64,
) -> Result<ThemeCopyResult, ServerError> {
    Ok(sqlx::query_as::<_, ThemeCopyResult>(
        r#"
        WITH inserted AS (
            INSERT INTO profile_theme_copies (owner_account_id, copier_account_id)
            VALUES ($1, $2)
            ON CONFLICT (owner_account_id, copier_account_id) DO NOTHING
            RETURNING owner_account_id
        ),
        updated AS (
            UPDATE account_profiles
            SET theme_copies_count = theme_copies_count + 1
            WHERE account_id = (SELECT owner_account_id FROM inserted)
            RETURNING theme_copies_count
        )
        SELECT
            EXISTS(SELECT 1 FROM inserted) AS copied,
            COALESCE(
                (SELECT theme_copies_count FROM updated),
                (SELECT theme_copies_count FROM account_profiles WHERE account_id = $1),
                0
            ) AS theme_copies_count
        "#,
    )
    .bind(owner_account_id)
    .bind(copier_account_id)
    .fetch_one(pool)
    .await?)
}

#[derive(FromRow)]
struct ProfileTagSqlRow {
    slug: String,
    label: String,
    description: String,
    color_hex: String,
    priority: i16,
}

/// Fetches admin-assigned account tags plus active class representative badge for a single profile.
pub async fn account_tags(pool: &PgPool, account_id: i64) -> Result<Vec<AccountTagBadge>, ServerError> {
    let rows = sqlx::query_as::<_, ProfileTagSqlRow>(
        r#"
        SELECT td.slug, td.label, td.description, td.color_hex, td.priority
        FROM account_tags at
        JOIN tag_definitions td ON td.slug = at.tag_slug
        WHERE at.account_id = $1
        UNION ALL
        SELECT
            'representante'::text AS slug,
            'Representante'::text AS label,
            ('Representante de Classe eleito da turma ' || cr.class_code)::text AS description,
            '#10B981'::text AS color_hex,
            90::smallint AS priority
        FROM class_representatives crep
        JOIN class_rooms cr ON cr.id = crep.room_id
        WHERE crep.account_id = $1
          AND cr.school_year = (
              SELECT COALESCE(MAX(sy.year), EXTRACT(YEAR FROM NOW())::int)
              FROM accounts_school_years asy
              JOIN school_years sy ON sy.id = asy.school_year_id
              WHERE asy.account_id = $1
          )
        ORDER BY priority DESC, slug ASC
        "#,
    )
    .bind(account_id)
    .fetch_all(pool)
    .await?;

    let mut tags: Vec<AccountTagBadge> = Vec::with_capacity(rows.len());
    for row in rows {
        if !tags.iter().any(|t| t.slug == row.slug) {
            tags.push(AccountTagBadge {
                slug: row.slug,
                label: row.label,
                description: row.description,
                color_hex: row.color_hex,
                priority: row.priority,
            });
        }
    }
    Ok(tags)
}

/// Splits `data:<mime>;base64,<payload>` into its content type and decoded bytes.
pub fn decode_data_url(data_url: &str) -> Option<(String, Vec<u8>)> {
    use base64::Engine as _;
    let rest = data_url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    if !mime.starts_with("image/") || mime.contains(['\r', '\n']) {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(payload.trim()).ok()?;
    Some((mime.to_string(), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMED: Visibility = Visibility {
        opted_in: true,
        hide_name: false,
        show_avatar: false,
        public_profile: false,
        discoverable: false,
        invisible: false,
        show_followers_list: true,
        show_following_list: true,
    };

    #[test]
    fn findable_by_ranking_name_or_explicit_opt_in_never_when_invisible() {
        assert!(NAMED.findable());
        assert!(!Visibility::default().findable(), "never answered anything");
        assert!(!Visibility { hide_name: true, ..NAMED }.findable(), "anonymous in the ranking");
        assert!(Visibility { discoverable: true, ..Visibility::default() }.findable(), "opted into search");
        assert!(Visibility { hide_name: true, discoverable: true, ..NAMED }.findable());
        assert!(!Visibility { invisible: true, discoverable: true, ..NAMED }.findable(), "invisible wins");
    }

    #[test]
    fn profile_accessible_when_named_in_ranking_or_discoverable_public() {
        assert!(NAMED.profile_visible(), "named in the ranking always has an accessible profile");
        assert!(Visibility { public_profile: true, ..NAMED }.profile_visible());
        assert!(!Visibility { public_profile: true, hide_name: true, ..NAMED }.profile_visible());
        assert!(Visibility { public_profile: true, discoverable: true, ..Visibility::default() }.profile_visible());
        assert!(!Visibility { discoverable: true, ..Visibility::default() }.profile_visible());
        assert!(!Visibility { public_profile: true, invisible: true, ..NAMED }.profile_visible());
    }

    #[test]
    fn avatar_follows_ranking_or_profile_visibility() {
        let shown = Visibility { show_avatar: true, ..NAMED };
        assert!(shown.avatar_visible());
        assert!(!Visibility { hide_name: true, ..shown }.avatar_visible());
        assert!(!NAMED.avatar_visible(), "hidden for non-friends when show_avatar is false");
        assert!(!Visibility { discoverable: true, ..Visibility::default() }.avatar_visible());
        assert!(
            !Visibility { discoverable: true, public_profile: true, ..Visibility::default() }
                .avatar_visible(),
            "show_avatar=false hides avatar even on public profile for non-friends"
        );
        assert!(
            Visibility {
                discoverable: true,
                public_profile: true,
                show_avatar: true,
                ..Visibility::default()
            }
            .avatar_visible()
        );
        assert!(!Visibility { invisible: true, ..shown }.avatar_visible());
    }

    #[test]
    fn decodes_image_data_urls_only() {
        let (mime, bytes) = decode_data_url("data:image/jpeg;base64,/9j/4A==").unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(bytes, vec![0xff, 0xd8, 0xff, 0xe0]);
        assert!(decode_data_url("data:text/html;base64,PGI+").is_none());
        assert!(decode_data_url("https://example.com/a.png").is_none());
        assert!(decode_data_url("data:image/png,raw").is_none());
    }

    #[test]
    fn sanitize_profile_theme_accepts_valid_and_normalizes_hex_and_name() {
        let raw = ProfileThemePayload {
            v: 99,
            name: Some("  Meu Tema Expressivo Muito Longo Demais Para Caber  ".to_string()),
            seed_hex: " #a1b2c3 ".to_string(),
            palette_style: "expressive".to_string(),
            contrast_level: 0.5,
            chroma_scale: 1.25,
            hue_shift: -45.0,
            tone_shift: 10.0,
            harmonize_grades: false,
        };
        let sanitized = sanitize_profile_theme(raw).expect("valid theme");
        assert_eq!(sanitized.v, 1);
        assert_eq!(sanitized.seed_hex, "#A1B2C3");
        assert_eq!(sanitized.palette_style, "expressive");
        assert_eq!(sanitized.contrast_level, 0.5);
        assert_eq!(sanitized.chroma_scale, 1.25);
        assert_eq!(sanitized.hue_shift, -45.0);
        assert_eq!(sanitized.tone_shift, 10.0);
        assert!(!sanitized.harmonize_grades);
        let name = sanitized.name.expect("truncated name");
        assert!(name.chars().count() <= 32);
        assert_eq!(name, "Meu Tema Expressivo Muito Longo");
    }

    #[test]
    fn sanitize_profile_theme_whitelists_all_palette_styles_and_falls_back_to_fidelity() {
        for style in ALLOWED_PALETTE_STYLES {
            let t = sanitize_profile_theme(ProfileThemePayload {
                v: 1,
                name: Some("   ".to_string()),
                seed_hex: "#10A37F".to_string(),
                palette_style: (*style).to_string(),
                contrast_level: 0.0,
                chroma_scale: 1.0,
                hue_shift: 0.0,
                tone_shift: 0.0,
                harmonize_grades: true,
            })
            .expect("valid style");
            assert_eq!(t.palette_style, *style);
            assert_eq!(t.name, None, "whitespace-only name becomes None");
        }

        let invalid_style = sanitize_profile_theme(ProfileThemePayload {
            v: 1,
            name: None,
            seed_hex: "#10A37F".to_string(),
            palette_style: "neonCyberpunk".to_string(),
            contrast_level: 0.0,
            chroma_scale: 1.0,
            hue_shift: 0.0,
            tone_shift: 0.0,
            harmonize_grades: true,
        })
        .expect("fallback style");
        assert_eq!(invalid_style.palette_style, "fidelity");
    }

    #[test]
    fn sanitize_profile_theme_clamps_out_of_range_and_handles_non_finite() {
        let clamped_high = sanitize_profile_theme(ProfileThemePayload {
            v: 1,
            name: None,
            seed_hex: "#ABCDEF".to_string(),
            palette_style: "vibrant".to_string(),
            contrast_level: 5.0,
            chroma_scale: 9.0,
            hue_shift: 720.0,
            tone_shift: 100.0,
            harmonize_grades: true,
        })
        .expect("clamped high");
        assert_eq!(clamped_high.contrast_level, 1.0);
        assert_eq!(clamped_high.chroma_scale, 2.0);
        assert_eq!(clamped_high.hue_shift, 180.0);
        assert_eq!(clamped_high.tone_shift, 20.0);

        let clamped_low = sanitize_profile_theme(ProfileThemePayload {
            v: 1,
            name: None,
            seed_hex: "#000000".to_string(),
            palette_style: "neutral".to_string(),
            contrast_level: -4.2,
            chroma_scale: -1.0,
            hue_shift: -500.0,
            tone_shift: -99.0,
            harmonize_grades: true,
        })
        .expect("clamped low");
        assert_eq!(clamped_low.contrast_level, -1.0);
        assert_eq!(clamped_low.chroma_scale, 0.2);
        assert_eq!(clamped_low.hue_shift, -180.0);
        assert_eq!(clamped_low.tone_shift, -20.0);

        let non_finite = sanitize_profile_theme(ProfileThemePayload {
            v: 1,
            name: None,
            seed_hex: "#FFFFFF".to_string(),
            palette_style: "tonalSpot".to_string(),
            contrast_level: f32::NAN,
            chroma_scale: f32::INFINITY,
            hue_shift: f32::NEG_INFINITY,
            tone_shift: f32::NAN,
            harmonize_grades: true,
        })
        .expect("non-finite defaults");
        assert_eq!(non_finite.contrast_level, 0.0);
        assert_eq!(non_finite.chroma_scale, 1.0);
        assert_eq!(non_finite.hue_shift, 0.0);
        assert_eq!(non_finite.tone_shift, 0.0);
    }

    #[test]
    fn sanitize_profile_theme_rejects_invalid_hex() {
        for bad in ["", "#123", "10A37F", "#GGGGGG", "#1234567", "rgb(0,0,0)"] {
            let res = sanitize_profile_theme(ProfileThemePayload {
                v: 1,
                name: None,
                seed_hex: bad.to_string(),
                palette_style: "fidelity".to_string(),
                contrast_level: 0.0,
                chroma_scale: 1.0,
                hue_shift: 0.0,
                tone_shift: 0.0,
                harmonize_grades: true,
            });
            assert!(res.is_none(), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn sanitize_theme_source_whitelists_expected_sources() {
        assert_eq!(sanitize_theme_source(Some("theme".to_string())), Some("theme".to_string()));
        assert_eq!(sanitize_theme_source(Some(" banner ".to_string())), Some("banner".to_string()));
        assert_eq!(sanitize_theme_source(Some("avatar".to_string())), Some("avatar".to_string()));
        assert_eq!(sanitize_theme_source(Some("THEME".to_string())), None);
        assert_eq!(sanitize_theme_source(Some("custom".to_string())), None);
        assert_eq!(sanitize_theme_source(None), None);
    }
}
