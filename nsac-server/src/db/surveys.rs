//! Quick in-app pulse surveys (`migrations/0020_in_app_surveys.sql`).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;

use crate::error::ServerError;

#[derive(Clone)]
pub struct SurveyRepo {
    db: PgPool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SurveyStatus {
    pub survey_id: String,
    pub answered: bool,
    pub answered_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SurveyQuestionSummary {
    pub key: String,
    pub count: i64,
    pub average: f64,
    pub distribution: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SurveyCommentItem {
    pub account_id: i64,
    pub class_code: String,
    pub comment: String,
    pub design_system: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SurveySummary {
    pub survey_id: String,
    pub total_responses: i64,
    pub questions: Vec<SurveyQuestionSummary>,
    pub material_you_usage: BTreeMap<String, i64>,
    pub themes_by_design_system: BTreeMap<String, i64>,
    pub themes_by_mode: BTreeMap<String, i64>,
    pub themes_by_preset: BTreeMap<String, i64>,
    pub comments: Vec<SurveyCommentItem>,
}

#[derive(sqlx::FromRow)]
struct SurveySummaryRow {
    account_id: i64,
    class_code: String,
    answers_json: Value,
    theme_json: Value,
    comment: Option<String>,
    created_at: DateTime<Utc>,
}

impl SurveyRepo {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }

    pub async fn get_status(
        &self,
        account_id: i64,
        survey_id: &str,
    ) -> Result<SurveyStatus, ServerError> {
        let answered_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT created_at FROM survey_responses WHERE survey_id = $1 AND account_id = $2",
        )
        .bind(survey_id)
        .bind(account_id)
        .fetch_optional(&self.db)
        .await?;

        Ok(SurveyStatus {
            survey_id: survey_id.to_string(),
            answered: answered_at.is_some(),
            answered_at,
        })
    }

    pub async fn submit_response(
        &self,
        account_id: i64,
        survey_id: &str,
        answers_json: &Value,
        theme_json: &Value,
        comment: Option<&str>,
    ) -> Result<SurveyStatus, ServerError> {
        let inserted: Option<DateTime<Utc>> = sqlx::query_scalar(
            "INSERT INTO survey_responses (survey_id, account_id, answers_json, theme_json, comment)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (survey_id, account_id) DO NOTHING
             RETURNING created_at",
        )
        .bind(survey_id)
        .bind(account_id)
        .bind(answers_json)
        .bind(theme_json)
        .bind(comment)
        .fetch_optional(&self.db)
        .await?;

        if let Some(ts) = inserted {
            return Ok(SurveyStatus {
                survey_id: survey_id.to_string(),
                answered: true,
                answered_at: Some(ts),
            });
        }

        // Already answered: return existing timestamp idempotently.
        self.get_status(account_id, survey_id).await
    }

    pub async fn get_summary(&self, survey_id: &str) -> Result<SurveySummary, ServerError> {
        let rows: Vec<SurveySummaryRow> = sqlx::query_as(
            "SELECT sr.account_id, a.class_code, sr.answers_json, sr.theme_json, sr.comment, sr.created_at
             FROM survey_responses sr
             JOIN accounts a ON a.id = sr.account_id
             WHERE sr.survey_id = $1
             ORDER BY sr.created_at DESC",
        )
        .bind(survey_id)
        .fetch_all(&self.db)
        .await?;

        let mut score_buckets: BTreeMap<String, (i64, i64, BTreeMap<String, i64>)> =
            BTreeMap::new();
        let mut material_you_usage: BTreeMap<String, i64> = BTreeMap::new();
        let mut themes_by_design_system: BTreeMap<String, i64> = BTreeMap::new();
        let mut themes_by_mode: BTreeMap<String, i64> = BTreeMap::new();
        let mut themes_by_preset: BTreeMap<String, i64> = BTreeMap::new();
        let mut comments: Vec<SurveyCommentItem> = Vec::new();

        for row in &rows {
            if let Some(scores) = row.answers_json.get("scores").and_then(Value::as_object) {
                for (key, val) in scores {
                    if let Some(n) = val.as_i64() {
                        let entry = score_buckets.entry(key.clone()).or_insert_with(|| {
                            let mut dist = BTreeMap::new();
                            for bucket in ["-2", "-1", "0", "1", "2"] {
                                dist.insert(bucket.to_string(), 0);
                            }
                            (0, 0, dist)
                        });
                        entry.0 += 1;
                        entry.1 += n;
                        *entry.2.entry(n.to_string()).or_insert(0) += 1;
                    }
                }
            }

            if let Some(usage) = row
                .answers_json
                .get("material_you_usage")
                .and_then(Value::as_str)
            {
                *material_you_usage.entry(usage.to_string()).or_insert(0) += 1;
            }

            let design_system = row
                .theme_json
                .get("design_system")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(ref ds) = design_system {
                *themes_by_design_system.entry(ds.clone()).or_insert(0) += 1;
            }
            if let Some(mode) = row.theme_json.get("mode").and_then(Value::as_str) {
                *themes_by_mode.entry(mode.to_string()).or_insert(0) += 1;
            }
            if let Some(preset) = row.theme_json.get("preset").and_then(Value::as_str) {
                *themes_by_preset.entry(preset.to_string()).or_insert(0) += 1;
            }

            if let Some(ref comment) = row.comment
                && !comment.trim().is_empty()
            {
                comments.push(SurveyCommentItem {
                    account_id: row.account_id,
                    class_code: row.class_code.clone(),
                    comment: comment.clone(),
                    design_system,
                    created_at: row.created_at,
                });
            }
        }

        let questions = score_buckets
            .into_iter()
            .map(|(key, (count, sum, distribution))| SurveyQuestionSummary {
                key,
                count,
                average: if count > 0 {
                    ((sum as f64 / count as f64) * 100.0).round() / 100.0
                } else {
                    0.0
                },
                distribution,
            })
            .collect();

        Ok(SurveySummary {
            survey_id: survey_id.to_string(),
            total_responses: rows.len() as i64,
            questions,
            material_you_usage,
            themes_by_design_system,
            themes_by_mode,
            themes_by_preset,
            comments,
        })
    }
}
