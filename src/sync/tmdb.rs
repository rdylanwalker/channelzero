use anyhow::{bail, Result};
use jiff::civil::Date;
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, warn};

use crate::config::{
    provider_meta_by_id, provider_search_url, slug_to_tmdb_provider_ids, slug_to_tmdb_store,
    tmdb_provider_id_to_slug, tvmaze_channel_to_slug, AppConfig,
};
use crate::models::{MediaType, OfferType, ProviderLink, ReleaseKind, SourceRating};
use crate::sync::RawProgram;

/// Safety cap per discover query (20 titles per page). Results are sorted by popularity,
/// so only the least popular titles are dropped if a very long window exceeds it.
const MAX_DISCOVER_PAGES: u32 = 25;
const MAX_ATTEMPTS: u32 = 3;
const TMDB_DIGITAL_RELEASE: i32 = 4;

/// Releases that were fetched, plus a description of any requests that failed.
#[derive(Debug)]
pub struct TmdbFetch {
    pub items: Vec<RawProgram>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TmdbMultiSearchResponse {
    results: Vec<TmdbMultiSearchItem>,
}

#[derive(Debug, Deserialize)]
struct TmdbMultiSearchItem {
    id: i64,
    media_type: Option<String>,
    title: Option<String>,
    name: Option<String>,
    overview: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    release_date: Option<String>,
    first_air_date: Option<String>,
    vote_average: Option<f64>,
    genre_ids: Option<Vec<i64>>,
}

#[derive(Debug, Deserialize)]
struct TmdbDiscoverResponse {
    results: Vec<TmdbDiscoverItem>,
    total_pages: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct TmdbDiscoverItem {
    id: i64,
    title: Option<String>,
    name: Option<String>,
    overview: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    release_date: Option<String>,
    first_air_date: Option<String>,
    vote_average: Option<f64>,
    genre_ids: Option<Vec<i64>>,
}

#[derive(Debug, Deserialize)]
struct TmdbWatchProvidersResponse {
    results: HashMap<String, TmdbRegionProviders>,
}

#[derive(Debug, Deserialize)]
struct TmdbRegionProviders {
    link: Option<String>,
    flatrate: Option<Vec<TmdbProviderEntry>>,
    rent: Option<Vec<TmdbProviderEntry>>,
    buy: Option<Vec<TmdbProviderEntry>>,
}

#[derive(Debug, Deserialize)]
struct TmdbReleaseDatesResponse {
    results: Vec<TmdbRegionReleaseDates>,
}

#[derive(Debug, Deserialize)]
struct TmdbRegionReleaseDates {
    iso_3166_1: String,
    release_dates: Vec<TmdbReleaseDate>,
}

#[derive(Debug, Deserialize)]
struct TmdbReleaseDate {
    /// For digital releases this names the service, or is blank for the rent/buy debut.
    note: Option<String>,
    release_date: String,
    #[serde(rename = "type")]
    release_type: i32,
}

#[derive(Debug, Deserialize)]
struct TmdbProviderEntry {
    provider_id: i64,
}

#[derive(Debug, Deserialize)]
struct TmdbExternalIds {
    imdb_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TmdbEnrichResponse {
    #[serde(rename = "watch/providers")]
    watch_providers: Option<TmdbWatchProvidersResponse>,
    external_ids: Option<TmdbExternalIds>,
    release_dates: Option<TmdbReleaseDatesResponse>,
    /// Original release date. Discover returns the regional date instead.
    release_date: Option<String>,
    last_air_date: Option<String>,
    last_episode_to_air: Option<TmdbEpisodeSummary>,
}

#[derive(Debug, Deserialize)]
struct TmdbEpisodeSummary {
    name: Option<String>,
    air_date: Option<String>,
    season_number: Option<i32>,
    episode_number: Option<i32>,
}

fn tmdb_genre_name(id: i64) -> Option<&'static str> {
    match id {
        28 => Some("Action"),
        12 => Some("Adventure"),
        16 => Some("Animation"),
        35 => Some("Comedy"),
        80 => Some("Crime"),
        99 => Some("Documentary"),
        18 => Some("Drama"),
        10751 => Some("Family"),
        14 => Some("Fantasy"),
        36 => Some("History"),
        27 => Some("Horror"),
        10402 => Some("Music"),
        9648 => Some("Mystery"),
        10749 => Some("Romance"),
        878 => Some("Science-Fiction"),
        10770 => Some("TV Movie"),
        53 => Some("Thriller"),
        10752 => Some("War"),
        37 => Some("Western"),
        10759 => Some("Action & Adventure"),
        10762 => Some("Kids"),
        10763 => Some("News"),
        10764 => Some("Reality"),
        10765 => Some("Sci-Fi & Fantasy"),
        10766 => Some("Soap"),
        10767 => Some("Talk"),
        10768 => Some("War & Politics"),
        _ => None,
    }
}

/// GET a TMDB endpoint as JSON, retrying rate limits and server errors.
/// Errors never include the URL, because it contains the API key.
async fn get_json<T: DeserializeOwned>(client: &Client, url: &str) -> Result<T> {
    let mut attempt = 1;
    loop {
        let resp = client.get(url).send().await.map_err(|e| e.without_url())?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp.json().await.map_err(|e| e.without_url())?);
        }
        let retryable = status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
        if !retryable || attempt >= MAX_ATTEMPTS {
            bail!("TMDB returned HTTP {status}");
        }
        let wait_secs = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1)
            .clamp(1, 10);
        debug!("TMDB HTTP {status}, retrying in {wait_secs}s");
        tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
        attempt += 1;
    }
}

/// Fetch every page of a discover query, skipping titles already in `seen`.
/// Pages fetched before a failure are kept.
async fn discover_all(
    client: &Client,
    query_url: &str,
    seen: &mut HashSet<i64>,
    errors: &mut Vec<String>,
) -> Vec<TmdbDiscoverItem> {
    let mut out = Vec::new();
    for page in 1..=MAX_DISCOVER_PAGES {
        let url = format!("{query_url}&sort_by=popularity.desc&page={page}");
        let data: TmdbDiscoverResponse = match get_json(client, &url).await {
            Ok(data) => data,
            Err(e) => {
                errors.push(e.to_string());
                break;
            }
        };
        out.extend(data.results.into_iter().filter(|item| seen.insert(item.id)));
        if page >= data.total_pages.unwrap_or(1) {
            break;
        }
    }
    out
}

pub async fn fetch_tmdb_releases(
    client: &Client,
    config: &AppConfig,
    api_key: &str,
    today: Date,
    lookback_days: u32,
) -> TmdbFetch {
    let min_date = crate::time::days_before(today, lookback_days as i64).to_string();
    let max_date = today.to_string();
    let region = &config.region;

    let subscription_ids = config
        .providers
        .iter()
        .flat_map(|slug| slug_to_tmdb_provider_ids(slug))
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join("|");
    let store_ids = config
        .providers
        .iter()
        .filter_map(|slug| slug_to_tmdb_store(slug))
        .map(|(id, _)| id.to_string())
        .collect::<Vec<_>>()
        .join("|");

    if subscription_ids.is_empty() {
        return TmdbFetch {
            items: Vec::new(),
            error: None,
        };
    }

    let discover = |kind: &str, provider_ids: &str, filters: &str| {
        format!(
            "https://api.themoviedb.org/3/discover/{kind}?api_key={api_key}&watch_region={region}&with_watch_providers={provider_ids}&{filters}"
        )
    };
    let digital_window = format!(
        "region={region}&with_release_type={TMDB_DIGITAL_RELEASE}&release_date.gte={min_date}&release_date.lte={max_date}"
    );

    let mut errors: Vec<String> = Vec::new();

    // 1. Movies: digital arrivals on subscription services, digital arrivals to rent or buy,
    //    then recent originals whose digital date TMDB doesn't have yet.
    let mut movie_queries = vec![discover(
        "movie",
        &subscription_ids,
        &format!("{digital_window}&with_watch_monetization_types=flatrate"),
    )];
    if !store_ids.is_empty() {
        movie_queries.push(discover(
            "movie",
            &store_ids,
            &format!("{digital_window}&with_watch_monetization_types=rent|buy"),
        ));
    }
    movie_queries.push(discover(
        "movie",
        &subscription_ids,
        &format!("primary_release_date.gte={min_date}&primary_release_date.lte={max_date}"),
    ));
    let mut seen_movie_ids = HashSet::new();
    let mut candidates: Vec<(TmdbDiscoverItem, MediaType, bool)> = Vec::new();
    for query in &movie_queries {
        let found = discover_all(client, query, &mut seen_movie_ids, &mut errors).await;
        candidates.extend(found.into_iter().map(|i| (i, MediaType::Movie, true)));
    }

    // 2. TV: new series first, then returning seasons / new episodes.
    let mut seen_tv_ids = HashSet::new();
    for (date_field, windowed) in [("first_air_date", false), ("air_date", true)] {
        let query = discover(
            "tv",
            &subscription_ids,
            &format!("{date_field}.gte={min_date}&{date_field}.lte={max_date}"),
        );
        let found = discover_all(client, &query, &mut seen_tv_ids, &mut errors).await;
        candidates.extend(found.into_iter().map(|i| (i, MediaType::Series, windowed)));
    }

    // 3. Enrich all candidates concurrently using a single append_to_response call per item.
    let sem = Arc::new(Semaphore::new(12));
    let mut set = JoinSet::new();
    for (item, media_type, windowed) in candidates {
        let permit = sem.clone();
        let client = client.clone();
        let config = config.clone();
        let api_key = api_key.to_string();
        let window = windowed.then(|| (min_date.clone(), max_date.clone()));
        let today = max_date.clone();
        set.spawn(async move {
            let _guard = permit.acquire().await?;
            let window = window
                .as_ref()
                .map(|(min, max)| (min.as_str(), max.as_str()));
            enrich_tmdb_item(&client, &config, &api_key, item, media_type, &today, window).await
        });
    }

    let mut items = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Ok(Some(prog))) => items.push(prog),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => errors.push(e.to_string()),
            Err(e) => errors.push(e.to_string()),
        }
    }

    TmdbFetch {
        items,
        error: summarize_errors(&errors),
    }
}

fn summarize_errors(errors: &[String]) -> Option<String> {
    let first = errors.first()?;
    Some(match errors.len() {
        1 => format!("{first}. Some releases may be missing."),
        n => format!("{n} requests failed, first error: {first}. Some releases may be missing."),
    })
}

fn encode_query_component(input: &str) -> String {
    input
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b' ' => "+".to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

pub async fn search_tmdb_catalog(
    client: &Client,
    config: &AppConfig,
    api_key: &str,
    query: &str,
) -> Result<Vec<RawProgram>> {
    let encoded = encode_query_component(query.trim());
    let url = format!(
        "https://api.themoviedb.org/3/search/multi?api_key={api_key}&query={encoded}&include_adult=false"
    );
    let data: TmdbMultiSearchResponse = get_json(client, &url).await?;
    let today = crate::time::today_in_tz(&config.timezone).to_string();

    let sem = Arc::new(Semaphore::new(8));
    let mut set = JoinSet::new();

    for entry in data.results.into_iter().take(12) {
        let media_type = match entry.media_type.as_deref() {
            Some("movie") => MediaType::Movie,
            Some("tv") => MediaType::Series,
            _ => continue,
        };
        let item = TmdbDiscoverItem {
            id: entry.id,
            title: entry.title,
            name: entry.name,
            overview: entry.overview,
            poster_path: entry.poster_path,
            backdrop_path: entry.backdrop_path,
            release_date: entry.release_date,
            first_air_date: entry.first_air_date,
            vote_average: entry.vote_average,
            genre_ids: entry.genre_ids,
        };
        let permit = sem.clone();
        let client = client.clone();
        let config = config.clone();
        let api_key = api_key.to_string();
        let today = today.clone();
        set.spawn(async move {
            let _guard = permit.acquire().await?;
            enrich_tmdb_item(&client, &config, &api_key, item, media_type, &today, None).await
        });
    }

    let mut out = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Ok(Some(prog))) => out.push(prog),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => warn!("TMDB search enrichment failed: {e}"),
            Err(e) => warn!("TMDB search task failed: {e}"),
        }
    }
    Ok(out)
}

/// When a movie became watchable on `providers`, according to its regional release dates.
///
/// Subscription titles use the latest arrival on a service that offers them. Rentals, and
/// subscriptions with no dated arrival, use the unlabeled digital debut. Returns `None` for
/// rentals that can only be pre-ordered.
fn movie_available_date(
    dates: &[TmdbReleaseDate],
    providers: &[ProviderLink],
    original_release: &str,
    today: &str,
) -> Option<String> {
    let digital: Vec<(&str, &str)> = dates
        .iter()
        .filter(|d| d.release_type == TMDB_DIGITAL_RELEASE)
        .filter_map(|d| {
            let date = d.release_date.get(0..10)?;
            Some((date, d.note.as_deref().unwrap_or("").trim()))
        })
        .collect();
    let released = || digital.iter().filter(|(date, _)| *date <= today);

    let on_service = released()
        .filter(|(_, note)| {
            note.split('/')
                .filter_map(tvmaze_channel_to_slug)
                .any(|slug| {
                    providers
                        .iter()
                        .any(|p| p.offer == OfferType::Subscription && p.id == slug)
                })
        })
        .map(|(date, _)| *date)
        .max();
    let debut = released()
        .filter(|(_, note)| note.is_empty())
        .map(|(date, _)| *date)
        .max();
    if let Some(date) = on_service.or(debut) {
        return Some(date.to_string());
    }

    let rental_only = providers.iter().all(|p| p.offer == OfferType::RentBuy);
    if rental_only && digital.iter().any(|(date, _)| *date > today) {
        return None;
    }
    Some(original_release.to_string())
}

/// Configured providers offering a title: subscriptions, or rent/buy stores if there are none.
fn provider_links(
    region: &TmdbRegionProviders,
    config: &AppConfig,
    title: &str,
) -> Vec<ProviderLink> {
    let mut links: Vec<ProviderLink> = Vec::new();
    for entry in region.flatrate.iter().flatten() {
        let Some(slug) = tmdb_provider_id_to_slug(entry.provider_id) else {
            continue;
        };
        if config.providers.iter().any(|p| p == slug) && !links.iter().any(|p| p.id == slug) {
            links.push(ProviderLink {
                id: slug.to_string(),
                name: provider_meta_by_id(slug)
                    .map(|m| m.name)
                    .unwrap_or_else(|| slug.to_string()),
                url: provider_search_url(slug, title),
                is_direct: false,
                offer: OfferType::Subscription,
            });
        }
    }
    if !links.is_empty() {
        return links;
    }

    for slug in &config.providers {
        let Some((store_id, store_name)) = slug_to_tmdb_store(slug) else {
            continue;
        };
        let mut offers = region.rent.iter().chain(region.buy.iter()).flatten();
        if offers.any(|entry| entry.provider_id == store_id) {
            links.push(ProviderLink {
                id: slug.clone(),
                name: store_name.to_string(),
                url: provider_search_url(slug, title),
                is_direct: false,
                offer: OfferType::RentBuy,
            });
        }
    }
    links
}

fn is_date_in_window(date: &str, min_date: &str, max_date: &str) -> bool {
    !date.is_empty() && date >= min_date && date <= max_date
}

fn format_tmdb_episode_info(ep: &TmdbEpisodeSummary) -> Option<String> {
    let ep_name = ep.name.as_deref().map(str::trim).filter(|s| !s.is_empty());
    match (ep.season_number, ep.episode_number, ep_name) {
        (Some(s), Some(e), Some(name)) => Some(format!("S{s:02}E{e:02} · {name}")),
        (Some(s), Some(e), None) => Some(format!("S{s:02}E{e:02}")),
        _ => ep_name.map(str::to_string),
    }
}

/// Build a program from a TMDB title, or `None` if it isn't available on a configured
/// provider or falls outside `window`. For series, `window` also marks returning shows.
async fn enrich_tmdb_item(
    client: &Client,
    config: &AppConfig,
    api_key: &str,
    item: TmdbDiscoverItem,
    media_type: MediaType,
    today: &str,
    window: Option<(&str, &str)>,
) -> Result<Option<RawProgram>> {
    let (title, listed_date, kind_path, appended) = match media_type {
        MediaType::Movie => (
            item.title.clone(),
            item.release_date.clone(),
            "movie",
            "watch/providers,external_ids,release_dates",
        ),
        MediaType::Series => (
            item.name.clone(),
            item.first_air_date.clone(),
            "tv",
            "watch/providers,external_ids",
        ),
    };
    let (Some(title), Some(listed_date)) = (title, listed_date.filter(|d| !d.is_empty())) else {
        return Ok(None);
    };

    let enrich_url = format!(
        "https://api.themoviedb.org/3/{kind_path}/{}?api_key={api_key}&append_to_response={appended}",
        item.id
    );
    let details: TmdbEnrichResponse = get_json(client, &enrich_url).await?;

    let original_release = details
        .release_date
        .clone()
        .filter(|d| !d.is_empty())
        .unwrap_or(listed_date);
    let release_year = original_release
        .get(0..4)
        .and_then(|y| y.parse::<i32>().ok());

    let region_data = details
        .watch_providers
        .as_ref()
        .and_then(|wp| wp.results.get(&config.region));
    let providers = region_data
        .map(|r| provider_links(r, config, &title))
        .unwrap_or_default();
    if providers.is_empty() {
        return Ok(None);
    }
    let tmdb_watch_link = region_data
        .and_then(|r| r.link.clone())
        .unwrap_or_else(|| format!("https://www.themoviedb.org/{kind_path}/{}", item.id));

    let (release_kind, release_date, episode_info) = match (&media_type, window) {
        (MediaType::Movie, _) => {
            let dates = details
                .release_dates
                .as_ref()
                .and_then(|r| r.results.iter().find(|d| d.iso_3166_1 == config.region))
                .map(|r| r.release_dates.as_slice())
                .unwrap_or_default();
            let Some(date) = movie_available_date(dates, &providers, &original_release, today)
            else {
                return Ok(None);
            };
            (ReleaseKind::NewTitle, date, None)
        }
        (MediaType::Series, Some(_)) => {
            let last_episode = details.last_episode_to_air.as_ref();
            let Some(air_date) = last_episode
                .and_then(|e| e.air_date.as_deref())
                .filter(|d| !d.is_empty())
                .or(details.last_air_date.as_deref())
            else {
                return Ok(None);
            };
            (
                ReleaseKind::NewEpisode,
                air_date.to_string(),
                last_episode.and_then(format_tmdb_episode_info),
            )
        }
        (MediaType::Series, None) => (ReleaseKind::NewTitle, original_release, None),
    };
    if window.is_some_and(|(min, max)| !is_date_in_window(&release_date, min, max)) {
        return Ok(None);
    }

    let imdb_id = details.external_ids.and_then(|e| e.imdb_id);

    let genres = item
        .genre_ids
        .unwrap_or_default()
        .into_iter()
        .filter_map(|id| tmdb_genre_name(id).map(|s| s.to_string()))
        .collect();

    let mut ratings = Vec::new();
    let rating = item.vote_average.filter(|&v| v > 0.0);
    if let Some(r) = rating {
        ratings.push(SourceRating {
            source: "TMDB".into(),
            score: format!("{r:.1}/10"),
            normalized_10: Some(r),
        });
    }

    Ok(Some(RawProgram {
        title,
        media_type,
        release_kind,
        release_date,
        release_year,
        episode_info,
        synopsis: item.overview.filter(|s| !s.trim().is_empty()),
        poster_url: item
            .poster_path
            .map(|p| format!("https://image.tmdb.org/t/p/w500{p}")),
        backdrop_url: item
            .backdrop_path
            .map(|p| format!("https://image.tmdb.org/t/p/w780{p}")),
        genres,
        providers,
        fallback_url: tmdb_watch_link,
        ratings,
        source: "TMDB".into(),
        imdb_id,
        tmdb_id: Some(item.id),
        tvmaze_id: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(id: &str, offer: OfferType) -> ProviderLink {
        ProviderLink {
            id: id.into(),
            name: id.into(),
            url: String::new(),
            is_direct: false,
            offer,
        }
    }

    fn release(release_type: i32, date: &str, note: &str) -> TmdbReleaseDate {
        TmdbReleaseDate {
            note: Some(note.into()),
            release_date: format!("{date}T00:00:00.000Z"),
            release_type,
        }
    }

    #[test]
    fn rental_uses_digital_debut_instead_of_theatrical_date() {
        let rental = [link("prime_video", OfferType::RentBuy)];
        let dates = [
            release(3, "2026-10-23", ""),
            release(4, "2026-12-08", ""),
            release(5, "2027-01-12", "Blu-ray / DVD"),
        ];
        let date = |today| movie_available_date(&dates, &rental, "2026-10-22", today);
        assert_eq!(date("2026-12-12").as_deref(), Some("2026-12-08"));
        // Pre-order only
        assert_eq!(date("2026-12-01"), None);
    }

    #[test]
    fn subscription_uses_latest_arrival_on_an_offering_service() {
        let dates = [
            release(4, "2026-05-19", ""),
            release(4, "2026-07-30", "Peacock"),
            release(4, "2026-11-30", "Netflix"),
            release(4, "2026-12-05", "Starz"),
            release(4, "2026-12-20", "Netflix"),
        ];
        let date = |id, offer| {
            movie_available_date(&dates, &[link(id, offer)], "2026-04-01", "2026-12-12").unwrap()
        };
        assert_eq!(date("netflix", OfferType::Subscription), "2026-11-30");
        assert_eq!(date("peacock", OfferType::Subscription), "2026-07-30");
        // No dated arrival on Hulu, and arrivals elsewhere don't make a rental new.
        assert_eq!(date("hulu", OfferType::Subscription), "2026-05-19");
        assert_eq!(date("prime_video", OfferType::RentBuy), "2026-05-19");
    }

    #[test]
    fn movie_date_handles_shared_notes_and_missing_dates() {
        let hulu = [link("hulu", OfferType::Subscription)];
        let dates = [release(4, "2026-11-29", "Disney+ / Hallmark+ / Hulu")];
        assert_eq!(
            movie_available_date(&dates, &hulu, "2026-11-28", "2026-12-12").as_deref(),
            Some("2026-11-29")
        );
        assert_eq!(
            movie_available_date(&[], &hulu, "2026-11-28", "2026-12-12").as_deref(),
            Some("2026-11-28")
        );
    }

    #[test]
    fn provider_links_fall_back_to_configured_rental_stores() {
        let mut config = AppConfig {
            port: 8080,
            data_dir: "/tmp".into(),
            static_dir: "/tmp".into(),
            region: "US".into(),
            timezone: "UTC".into(),
            new_release_days: 30,
            refresh_interval_hours: 6,
            providers: vec!["netflix".into(), "prime_video".into()],
            sources: Default::default(),
        };
        let mut region: TmdbRegionProviders = serde_json::from_str(
            r#"{"rent": [{"provider_id": 10}, {"provider_id": 2}], "buy": [{"provider_id": 10}]}"#,
        )
        .unwrap();

        // Apple (2) isn't configured, and Amazon is listed once for rent and buy.
        let rentals = provider_links(&region, &config, "Wildwood");
        assert_eq!(rentals.len(), 1);
        assert_eq!(rentals[0].id, "prime_video");
        assert_eq!(rentals[0].name, "Amazon Video");
        assert_eq!(rentals[0].offer, OfferType::RentBuy);

        region.flatrate = Some(vec![TmdbProviderEntry { provider_id: 8 }]);
        let subscriptions = provider_links(&region, &config, "Wildwood");
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].id, "netflix");
        assert_eq!(subscriptions[0].offer, OfferType::Subscription);

        config.providers = vec!["hulu".into()];
        assert!(provider_links(&region, &config, "Wildwood").is_empty());
    }

    #[tokio::test]
    async fn request_errors_do_not_leak_the_api_key() {
        let url = "http://127.0.0.1:1/3/movie/1?api_key=supersecret";
        let err = get_json::<TmdbDiscoverResponse>(&Client::new(), url)
            .await
            .unwrap_err();
        assert!(!format!("{err:?}").contains("supersecret"));
    }

    #[test]
    fn summarize_errors_reports_count_and_first_error() {
        assert_eq!(summarize_errors(&[]), None);
        let one = summarize_errors(&["HTTP 401".into()]).unwrap();
        assert!(one.starts_with("HTTP 401."));
        let two = summarize_errors(&["HTTP 429".into(), "timeout".into()]).unwrap();
        assert!(two.contains("2 requests failed") && two.contains("HTTP 429"));
    }

    #[test]
    fn date_window_check_handles_bounds_and_empty() {
        assert!(!is_date_in_window("", "2026-10-01", "2026-10-31"));
        assert!(!is_date_in_window("2026-09-30", "2026-10-01", "2026-10-31"));
        assert!(is_date_in_window("2026-10-01", "2026-10-01", "2026-10-31"));
        assert!(is_date_in_window("2026-10-15", "2026-10-01", "2026-10-31"));
        assert!(is_date_in_window("2026-10-31", "2026-10-01", "2026-10-31"));
        assert!(!is_date_in_window("2026-11-01", "2026-10-01", "2026-10-31"));
    }

    #[test]
    fn episode_info_formats_season_episode_and_name() {
        let full = TmdbEpisodeSummary {
            name: Some("The Ascension".into()),
            air_date: Some("2026-06-24".into()),
            season_number: Some(4),
            episode_number: Some(12),
        };
        assert_eq!(
            format_tmdb_episode_info(&full).as_deref(),
            Some("S04E12 · The Ascension")
        );

        let no_name = TmdbEpisodeSummary {
            name: Some("  ".into()),
            air_date: None,
            season_number: Some(4),
            episode_number: Some(1),
        };
        assert_eq!(
            format_tmdb_episode_info(&no_name).as_deref(),
            Some("S04E01")
        );

        let only_name = TmdbEpisodeSummary {
            name: Some("Special".into()),
            air_date: None,
            season_number: None,
            episode_number: None,
        };
        assert_eq!(
            format_tmdb_episode_info(&only_name).as_deref(),
            Some("Special")
        );
    }
}
