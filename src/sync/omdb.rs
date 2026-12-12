use jiff::{civil::Date, Timestamp};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use tokio::task::JoinSet;
use tracing::{debug, warn};

use super::MergedProgram;
use crate::db::{CachedRatings, Database};
use crate::models::{ReleaseKind, SourceRating};

/// Lookups allowed in any 24 hours, kept below the free tier's limit of 1,000 per day.
const DAILY_LOOKUP_BUDGET: usize = 900;
const CONCURRENT_LOOKUPS: usize = 8;
const DAY_SECS: i64 = 24 * 60 * 60;
/// Titles released within this many days can be refreshed daily instead of weekly.
const RECENT_RELEASE_DAYS: i64 = 14;

#[derive(Debug)]
enum LookupError {
    /// The key is invalid or its daily limit is used up, so further lookups would fail too.
    Rejected(String),
    Failed(String),
}

#[derive(Debug, Deserialize)]
struct OmdbResponse {
    #[serde(rename = "Response")]
    response: String,
    #[serde(rename = "Error")]
    error: Option<String>,
    #[serde(rename = "imdbRating")]
    imdb_rating: Option<String>,
    #[serde(rename = "Ratings")]
    ratings: Option<Vec<OmdbRatingEntry>>,
}

#[derive(Debug, Deserialize)]
struct OmdbRatingEntry {
    #[serde(rename = "Source")]
    source: String,
    #[serde(rename = "Value")]
    value: String,
}

async fn fetch_omdb_ratings(
    client: &Client,
    api_key: &str,
    imdb_id: &str,
) -> Result<Vec<SourceRating>, LookupError> {
    let url = format!("https://www.omdbapi.com/?i={imdb_id}&apikey={api_key}");
    // Errors must not include the URL, because it contains the API key.
    let failed = |e: reqwest::Error| LookupError::Failed(e.without_url().to_string());
    let resp = client.get(&url).send().await.map_err(failed)?;
    let status = resp.status();
    let body = resp.text().await.map_err(failed)?;
    parse_response(status, &body)
}

/// Scores from an OMDb response, which are empty if OMDb has none for the title.
fn parse_response(status: StatusCode, body: &str) -> Result<Vec<SourceRating>, LookupError> {
    let parsed = serde_json::from_str::<OmdbResponse>(body);
    if status == StatusCode::UNAUTHORIZED {
        let reason = parsed.ok().and_then(|d| d.error);
        return Err(LookupError::Rejected(
            reason.unwrap_or_else(|| "API key rejected".into()),
        ));
    }
    if !status.is_success() {
        return Err(LookupError::Failed(format!("HTTP {status}")));
    }
    let data = parsed.map_err(|e| LookupError::Failed(format!("unreadable response: {e}")))?;
    if data.response != "True" {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    if let Some(imdb) = data.imdb_rating {
        if imdb != "N/A" {
            let norm = imdb.parse::<f64>().ok();
            out.push(SourceRating {
                source: "IMDb".into(),
                score: format!("{imdb}/10"),
                normalized_10: norm,
            });
        }
    }

    if let Some(entries) = data.ratings {
        for entry in entries {
            if entry.source == "Rotten Tomatoes" {
                let norm = entry
                    .value
                    .trim_end_matches('%')
                    .parse::<f64>()
                    .ok()
                    .map(|v| v / 10.0);
                out.push(SourceRating {
                    source: "Rotten Tomatoes".into(),
                    score: entry.value,
                    normalized_10: norm,
                });
            } else if entry.source == "Metacritic" {
                let norm = entry
                    .value
                    .split('/')
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .map(|v| v / 10.0);
                out.push(SourceRating {
                    source: "Metacritic".into(),
                    score: entry.value,
                    normalized_10: norm,
                });
            }
        }
    }

    Ok(out)
}

/// IMDb IDs to look up now: titles never looked up first, then the most outdated ones.
fn plan_lookups(
    programs: &[MergedProgram],
    cache: &HashMap<String, CachedRatings>,
    today: Date,
    now: i64,
) -> Vec<String> {
    let recent_since = crate::time::days_before(today, RECENT_RELEASE_DAYS).to_string();
    let mut planned = HashSet::new();
    let mut due: Vec<(i64, &str)> = Vec::new();
    for prog in programs {
        let Some(imdb_id) = prog.imdb_id.as_deref() else {
            continue;
        };
        let last_lookup = match cache.get(imdb_id) {
            None => i64::MIN,
            Some(cached) => {
                // Scores move quickly for new titles, but not for long-running shows.
                let changing =
                    prog.release_kind == ReleaseKind::NewTitle || cached.ratings.is_empty();
                let daily = changing && prog.release_date >= recent_since;
                let max_age = if daily { DAY_SECS } else { 7 * DAY_SECS };
                if now - cached.fetched_at < max_age {
                    continue;
                }
                cached.fetched_at
            }
        };
        if planned.insert(imdb_id) {
            due.push((last_lookup, imdb_id));
        }
    }
    // Stable sort, so titles never looked up stay in newest-first order.
    due.sort_by_key(|(last_lookup, _)| *last_lookup);
    due.into_iter().map(|(_, id)| id.to_string()).collect()
}

/// Look up missing or outdated scores within the daily budget and save them.
/// Returns a description of any problem that left titles without current scores.
pub(super) async fn refresh_ratings(
    db: &Database,
    client: &Client,
    api_key: &str,
    programs: &[MergedProgram],
    today: Date,
) -> anyhow::Result<Option<String>> {
    let now = Timestamp::now().as_second();
    let cache = db.get_omdb_ratings().await?;
    let used = cache
        .values()
        .filter(|c| now - c.fetched_at < DAY_SECS)
        .count();
    let mut due = plan_lookups(programs, &cache, today, now);
    let budget = DAILY_LOOKUP_BUDGET.saturating_sub(used);
    let postponed = due.len().saturating_sub(budget);
    due.truncate(budget);
    debug!("OMDb: {} lookups due, {postponed} postponed", due.len());

    let mut queue = due.into_iter();
    let mut set = JoinSet::new();
    let mut rejected: Option<String> = None;
    let mut failures = 0usize;
    let mut first_failure: Option<String> = None;
    loop {
        while rejected.is_none() && set.len() < CONCURRENT_LOOKUPS {
            let Some(imdb_id) = queue.next() else { break };
            let client = client.clone();
            let key = api_key.to_string();
            set.spawn(async move {
                let result = fetch_omdb_ratings(&client, &key, &imdb_id).await;
                (imdb_id, result)
            });
        }
        let Some(joined) = set.join_next().await else {
            break;
        };
        let (imdb_id, result) = joined?;
        match result {
            Ok(ratings) => db.save_omdb_ratings(&imdb_id, &ratings, now).await?,
            Err(LookupError::Rejected(reason)) => rejected = Some(reason),
            Err(LookupError::Failed(reason)) => {
                failures += 1;
                first_failure.get_or_insert(reason);
            }
        }
    }

    let problem = if let Some(reason) = rejected {
        Some(format!(
            "OMDb refused lookups: {reason} Saved scores are still shown."
        ))
    } else if let Some(reason) = first_failure {
        Some(format!(
            "{failures} OMDb lookups failed, first error: {reason}. They will be retried next sync."
        ))
    } else if postponed > 0 {
        Some(format!(
            "{postponed} titles are waiting for scores because today's {DAILY_LOOKUP_BUDGET} lookups are used up."
        ))
    } else {
        None
    };
    if let Some(p) = &problem {
        warn!("{p}");
    }
    Ok(problem)
}

/// Add saved OMDb scores to programs. Returns how many programs have them.
pub(super) async fn apply_saved_ratings(
    db: &Database,
    programs: &mut [MergedProgram],
) -> anyhow::Result<usize> {
    let cache = db.get_omdb_ratings().await?;
    let mut count = 0;
    for prog in programs {
        let Some(cached) = prog.imdb_id.as_ref().and_then(|id| cache.get(id)) else {
            continue;
        };
        if cached.ratings.is_empty() {
            continue;
        }
        for rating in &cached.ratings {
            if !prog.ratings.iter().any(|r| r.source == rating.source) {
                prog.ratings.push(rating.clone());
            }
        }
        if !prog.sources.iter().any(|s| s == "OMDb") {
            prog.sources.push("OMDb".into());
        }
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MediaType;

    fn program(imdb_id: &str, release_date: &str, release_kind: ReleaseKind) -> MergedProgram {
        MergedProgram {
            dedup_key: imdb_id.into(),
            title: imdb_id.into(),
            media_type: MediaType::Movie,
            release_kind,
            release_date: release_date.into(),
            release_year: None,
            episode_info: None,
            synopsis: None,
            poster_url: None,
            backdrop_url: None,
            genres: vec![],
            providers: vec![],
            fallback_url: String::new(),
            ratings: vec![],
            sources: vec!["TMDB".into()],
            imdb_id: Some(imdb_id.into()),
            tmdb_id: None,
            tvmaze_id: None,
        }
    }

    fn imdb(score: f64) -> SourceRating {
        SourceRating {
            source: "IMDb".into(),
            score: format!("{score}/10"),
            normalized_10: Some(score),
        }
    }

    #[test]
    fn parses_scores_missing_titles_and_rejections() {
        let body = r#"{"Response":"True","imdbRating":"7.9","Ratings":[
            {"Source":"Rotten Tomatoes","Value":"91%"},{"Source":"Metacritic","Value":"74/100"}]}"#;
        let ratings = parse_response(StatusCode::OK, body).unwrap();
        let scores: Vec<_> = ratings.iter().filter_map(|r| r.normalized_10).collect();
        assert_eq!(scores, vec![7.9, 9.1, 7.4]);

        let missing = r#"{"Response":"False","Error":"Error getting data."}"#;
        assert!(parse_response(StatusCode::OK, missing).unwrap().is_empty());

        let limit = r#"{"Response":"False","Error":"Request limit reached!"}"#;
        assert!(matches!(
            parse_response(StatusCode::UNAUTHORIZED, limit),
            Err(LookupError::Rejected(reason)) if reason == "Request limit reached!"
        ));
        assert!(matches!(
            parse_response(StatusCode::BAD_GATEWAY, "<html>"),
            Err(LookupError::Failed(_))
        ));
    }

    #[test]
    fn plans_missing_titles_first_then_outdated_ones() {
        let today = jiff::civil::date(2026, 12, 12);
        let now = 100 * DAY_SECS;
        let cached = |days_ago: i64, ratings: Vec<SourceRating>| CachedRatings {
            ratings,
            fetched_at: now - days_ago * DAY_SECS,
        };
        let cache = HashMap::from([
            ("fresh".to_string(), cached(0, vec![imdb(7.0)])),
            ("new-movie".to_string(), cached(2, vec![imdb(7.0)])),
            ("show-scored".to_string(), cached(2, vec![imdb(7.0)])),
            ("show-unscored".to_string(), cached(3, vec![])),
            ("older-movie".to_string(), cached(6, vec![imdb(7.0)])),
            ("oldest-movie".to_string(), cached(8, vec![imdb(7.0)])),
        ]);
        let programs = [
            program("fresh", "2026-12-11", ReleaseKind::NewTitle),
            program("new-movie", "2026-12-10", ReleaseKind::NewTitle),
            program("show-scored", "2026-12-10", ReleaseKind::NewEpisode),
            program("show-unscored", "2026-12-10", ReleaseKind::NewEpisode),
            program("missing-a", "2026-12-09", ReleaseKind::NewTitle),
            program("missing-b", "2026-11-20", ReleaseKind::NewEpisode),
            program("missing-a", "2026-11-20", ReleaseKind::NewTitle),
            program("older-movie", "2026-11-20", ReleaseKind::NewTitle),
            program("oldest-movie", "2026-11-20", ReleaseKind::NewTitle),
        ];
        assert_eq!(
            plan_lookups(&programs, &cache, today, now),
            vec![
                "missing-a",
                "missing-b",
                "oldest-movie",
                "show-unscored",
                "new-movie"
            ]
        );
    }

    #[tokio::test]
    async fn saved_scores_are_applied_without_new_lookups() {
        let tmp = std::env::temp_dir().join(format!("cz_omdb_{}", uuid::Uuid::new_v4()));
        let db = Database::connect_and_init(tmp.to_str().unwrap())
            .await
            .unwrap();
        db.save_omdb_ratings("tt1", &[imdb(8.2)], 1).await.unwrap();
        db.save_omdb_ratings("tt2", &[], 1).await.unwrap();

        let mut programs = [
            program("tt1", "2026-12-01", ReleaseKind::NewTitle),
            program("tt2", "2026-12-01", ReleaseKind::NewTitle),
        ];
        assert_eq!(apply_saved_ratings(&db, &mut programs).await.unwrap(), 1);
        assert_eq!(programs[0].ratings[0].score, "8.2/10");
        assert_eq!(programs[0].sources, vec!["TMDB", "OMDb"]);
        assert_eq!(programs[1].sources, vec!["TMDB"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
