mod response;

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;
use strsim::normalized_levenshtein;
use tmdb_client::apis::{
    Error as TmdbApiError,
    collections_api::{
        CollectionDetailsParams,
        collection_details,
    },
    configuration::Configuration as TmdbConfiguration,
    find_api::{
        FindByIdParams,
        find_by_id,
    },
    tv_episodes_api::{
        TvEpisodeDetailsParams,
        tv_episode_details,
    },
    tv_seasons_api::{
        TvSeasonDetailsParams,
        tv_season_details,
    },
    tv_series_api::{
        TvSeriesDetailsParams,
        tv_series_details,
    },
};
use tmdb_client::models::{
    MovieListItem,
    TvEpisodeDetails,
    TvSeasonDetails,
};

use crate::config::{
    MetadataProviderId,
    MetadataProviderSettings,
    MetadataSettings,
};
use crate::metadata::{
    MediaLibraryKind,
    MetadataItemKind,
    MetadataProviderDescriptor,
    MetadataProviderRole,
    MetadataSearchResult,
    ProviderDescendantTarget,
    ProviderExternalId,
    ProviderMetadataCollection,
    ProviderMetadataDetails,
    ProviderMetadataPerson,
    StoredMetadataSnapshot,
    cleanup_movie_title,
    extract_release_year,
    managed_metadata_asset_dir,
    metadata_asset_db_path,
    metadata_response_cache_key,
    movie_match_score,
    normalize_external_id_source,
    parse_movie_name,
    preferred_image_url_by_format,
    provider_settings,
    read_metadata_response_cache_text,
    show_search_query,
    try_cache_item_artwork,
    write_metadata_response_cache_text,
};

const TMDB_IMAGE_BASE: &str = "https://image.tmdb.org/t/p";

pub(crate) fn descriptor() -> MetadataProviderDescriptor {
    MetadataProviderDescriptor {
        id: MetadataProviderId::Tmdb,
        display_name: "TheMovieDB".into(),
        description: "Primary movie and television metadata provider for Koko.".into(),
        supported_kinds: vec![
            MediaLibraryKind::Movies,
            MediaLibraryKind::Shows,
        ],
        requires_api_key: true,
        implemented: true,
        role: MetadataProviderRole::Primary,
        extends_provider_ids: Vec::new(),
        attribution_text: "Metadata and artwork provided by The Movie Database (TMDB).".into(),
        attribution_url: "https://www.themoviedb.org/".into(),
        logo_light_url: Some("/assets/providers/tmdb.svg".into()),
        logo_dark_url: Some("/assets/providers/tmdb.svg".into()),
    }
}

pub(crate) fn metadata_item_kind(media_type: Option<&str>) -> MetadataItemKind {
    match media_type
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "movie" => MetadataItemKind::Movie,
        "tv" => MetadataItemKind::Show,
        "tv_season" => MetadataItemKind::Season,
        "tv_episode" => MetadataItemKind::Episode,
        "collection" => MetadataItemKind::Collection,
        "person" => MetadataItemKind::Person,
        "company" => MetadataItemKind::Company,
        _ => MetadataItemKind::Item,
    }
}

pub(crate) async fn search(
    settings: &MetadataSettings,
    query: &str,
    media_type: Option<&str>,
) -> Result<Vec<MetadataSearchResult>, String> {
    let provider = tmdb_provider_settings(settings)?;
    let api_key = tmdb_api_key_from_provider(&provider)?;
    let query = query.to_string();
    let language = provider.language;
    let expected_media_type = media_type.map(|value| value.trim().to_ascii_lowercase());
    run_tmdb_blocking(move || {
        let client = TmdbConfiguration::with_api_key(api_key);
        Ok(search_tmdb(&client, &query, &language)?
            .into_iter()
            .filter(|result| {
                expected_media_type
                    .as_deref()
                    .map(|expected| result.media_type == expected)
                    .unwrap_or(true)
            })
            .collect())
    })
    .await
}

fn search_tmdb(
    client: &TmdbConfiguration,
    query: &str,
    language: &str,
) -> Result<Vec<MetadataSearchResult>, String> {
    // The generated multi-search model omits first_air_date on TV results.
    let payload = get_tmdb_json(
        client,
        "search/multi",
        &[
            ("query", query),
            ("language", language),
            ("page", "1"),
            ("include_adult", "false"),
        ],
    )
    .map_err(|error| format!("TMDB search query {query:?} failed: {error}"))?;
    Ok(payload
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(search_result_from_value)
        .collect())
}

pub(crate) async fn fetch_snapshot(
    settings: &MetadataSettings,
    external_id: &str,
    media_type: &str,
    include_person_details: bool,
) -> Result<StoredMetadataSnapshot, String> {
    let provider = tmdb_provider_settings(settings)?;
    let api_key = tmdb_api_key_from_provider(&provider)?;
    let language = provider.language;
    let image_languages = tmdb_include_image_languages(&language);
    let external_id_number = parse_external_id(external_id, media_type)?;
    let external_id_string = external_id.to_string();
    let normalized_media_type = media_type.trim().to_ascii_lowercase();

    run_tmdb_blocking(move || match normalized_media_type.as_str() {
        "movie" => {
            let client = TmdbConfiguration::with_api_key(api_key);
            let details = localized_tmdb_details(
                &client,
                &format!("movie/{external_id_number}"),
                &language,
                &image_languages,
                "videos,images,release_dates,external_ids,credits",
            )
            .map_err(|error| {
                format!(
                    "TMDB details lookup for movie:{} failed: {}",
                    external_id_string, error
                )
            })?;
            let payload_json = enriched_tmdb_payload_json(
                &client,
                &details,
                &language,
                &image_languages,
                include_person_details,
            );
            let mut snapshot = movie_snapshot_from_details(&external_id_string, &details);
            snapshot.provider_payload_json = payload_json;
            Ok(snapshot)
        }
        "tv" => {
            let client = TmdbConfiguration::with_api_key(api_key);
            let details = localized_tmdb_details(
                &client,
                &format!("tv/{external_id_number}"),
                &language,
                &image_languages,
                "videos,images,content_ratings,external_ids,credits",
            )
            .map_err(|error| {
                format!(
                    "TMDB details lookup for tv:{} failed: {}",
                    external_id_string, error
                )
            })?;
            let payload_json = enriched_tmdb_payload_json(
                &client,
                &details,
                &language,
                &image_languages,
                include_person_details,
            );
            let mut snapshot = tv_snapshot_from_details(&external_id_string, &details);
            snapshot.provider_payload_json = payload_json;
            Ok(snapshot)
        }
        other => Err(format!("Unsupported TMDB media type: {}", other)),
    })
    .await
}

fn tmdb_include_image_languages(language: &str) -> String {
    let base_language = language
        .split(['-', '_'])
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("en");

    if base_language.eq_ignore_ascii_case("null") {
        "null".into()
    } else {
        format!("{base_language},null")
    }
}

pub(crate) async fn guess_movie_match(
    settings: &MetadataSettings,
    relative_path: &str,
    display_title: &str,
) -> Result<Option<MetadataSearchResult>, String> {
    let parsed = parse_movie_name(relative_path, display_title);
    if parsed.title.trim().is_empty() {
        return Ok(None);
    }

    if let Some(tmdb_id) = parsed.provider_id("tmdb").map(str::to_string) {
        let snapshot = fetch_snapshot(settings, &tmdb_id, "movie", false).await?;
        return Ok(Some(MetadataSearchResult {
            provider_id: MetadataProviderId::Tmdb,
            external_id: tmdb_id,
            media_type: "movie".into(),
            title: snapshot.title.unwrap_or(parsed.title),
            overview: snapshot.overview,
            artwork_url: snapshot.artwork_url,
            backdrop_url: snapshot.backdrop_url,
            release_year: snapshot.release_year,
            score: Some(1.0),
            track_count: None,
        }));
    }
    if let Some(tvdb_id) = parsed.provider_id("tvdb").map(str::to_string) {
        if let Some(result) = find_tmdb_movie_by_external_id(settings, &tvdb_id, "tvdb_id").await? {
            return Ok(Some(result));
        }
    }
    if let Some(imdb_id) = parsed.provider_id("imdb").map(str::to_string) {
        if let Some(result) = find_tmdb_movie_by_external_id(settings, &imdb_id, "imdb_id").await? {
            return Ok(Some(result));
        }
    }

    let mut best_result = None;
    let mut best_score = 0.0;
    for result in search(settings, &parsed.title, Some("movie")).await? {
        if result.media_type != "movie" {
            continue;
        }

        let score = movie_match_score(&parsed, &result);
        if score > best_score {
            best_score = score;
            best_result = Some(result);
        }
    }

    Ok((best_score >= 0.78).then_some(best_result).flatten())
}

async fn find_tmdb_movie_by_external_id(
    settings: &MetadataSettings,
    external_id: &str,
    external_source: &str,
) -> Result<Option<MetadataSearchResult>, String> {
    let provider = tmdb_provider_settings(settings)?;
    let api_key = tmdb_api_key_from_provider(&provider)?;
    let language = provider.language;
    let external_id = external_id.to_string();
    let external_source = external_source.to_string();
    run_tmdb_blocking(move || {
        let client = TmdbConfiguration::with_api_key(api_key);
        let payload = find_by_id(
            &client,
            FindByIdParams {
                external_id: external_id.clone(),
                external_source: external_source.clone(),
                language: Some(language),
            },
        )
        .map_err(|error| {
            format!(
                "TMDB external id lookup for {}:{} failed: {}",
                external_source,
                external_id,
                tmdb_api_error(error)
            )
        })?;
        Ok(payload
            .movie_results
            .unwrap_or_default()
            .into_iter()
            .find_map(movie_search_result_from_object))
    })
    .await
}

pub(crate) async fn guess_show_match(
    settings: &MetadataSettings,
    relative_path: &str,
    display_title: &str,
) -> Result<Option<MetadataSearchResult>, String> {
    let query = show_search_query(relative_path, display_title);
    if query.trim().is_empty() {
        return Ok(None);
    }

    let mut best_result = None;
    let mut best_score = 0.0;
    for result in search(settings, &query, Some("tv")).await? {
        if result.media_type != "tv" {
            continue;
        }

        let score = normalized_levenshtein(
            &cleanup_movie_title(&query).to_ascii_lowercase(),
            &cleanup_movie_title(&result.title).to_ascii_lowercase(),
        );
        if score > best_score {
            best_score = score;
            best_result = Some(result);
        }
    }

    Ok((best_score >= 0.78).then_some(best_result).flatten())
}

pub(crate) async fn load_show_descendant_targets(
    settings: &MetadataSettings,
    show_external_id: &str,
) -> Result<Vec<ProviderDescendantTarget>, String> {
    let provider = tmdb_provider_settings(settings)?;
    let api_key = tmdb_api_key_from_provider(&provider)?;
    let language = provider.language;
    let show_id = parse_external_id(show_external_id, "tv")?;
    let show_external_id = show_external_id.to_string();
    run_tmdb_blocking(move || {
        let client = TmdbConfiguration::with_api_key(api_key);
        let details = tv_series_details(
            &client,
            TvSeriesDetailsParams {
                series_id: show_id,
                language: Some(language.clone()),
                ..Default::default()
            },
        )
        .map_err(|error| {
            format!(
                "TMDB descendant lookup for tv:{} failed: {}",
                show_external_id,
                tmdb_api_error(error)
            )
        })?;

        let mut season_numbers = details
            .seasons
            .unwrap_or_default()
            .into_iter()
            .filter_map(|season| season.season_number)
            .filter(|season_number| *season_number > 0)
            .collect::<Vec<_>>();
        season_numbers.sort_unstable();
        season_numbers.dedup();

        let mut targets = Vec::new();
        for season_number in season_numbers {
            let season_details = tv_season_details(
                &client,
                TvSeasonDetailsParams {
                    series_id: show_id,
                    season_number,
                    language: Some(language.clone()),
                    ..Default::default()
                },
            )
            .map_err(|error| {
                format!(
                    "TMDB descendant lookup for tv:{} season {} failed: {}",
                    show_external_id,
                    season_number,
                    tmdb_api_error(error)
                )
            })?;
            for episode in season_details.episodes.unwrap_or_default() {
                let Some(episode_number) = episode.episode_number.filter(|number| *number > 0)
                else {
                    continue;
                };
                targets.push(ProviderDescendantTarget {
                    season_number,
                    episode_number,
                    season_external_id: season_number.to_string(),
                    episode_external_id: episode_number.to_string(),
                });
            }
        }

        Ok(targets)
    })
    .await
}

pub(crate) async fn fetch_season_snapshot(
    settings: &MetadataSettings,
    show_external_id: &str,
    season_number: i32,
    include_person_details: bool,
) -> Result<StoredMetadataSnapshot, String> {
    let provider = tmdb_provider_settings(settings)?;
    let api_key = tmdb_api_key_from_provider(&provider)?;
    let language = provider.language;
    let show_id = parse_external_id(show_external_id, "tv")?;
    let show_external_id = show_external_id.to_string();
    run_tmdb_blocking(move || {
        let client = TmdbConfiguration::with_api_key(api_key);
        let details = tv_season_details(
            &client,
            TvSeasonDetailsParams {
                series_id: show_id,
                season_number,
                append_to_response: Some("credits".into()),
                language: Some(language.clone()),
            },
        )
        .map_err(|error| {
            format!(
                "TMDB season lookup for tv:{}:season:{} failed: {}",
                show_external_id,
                season_number,
                tmdb_api_error(error)
            )
        })?;
        let payload_json = enriched_tmdb_payload_json(
            &client,
            &details,
            &language,
            "null",
            include_person_details,
        );
        let mut snapshot = season_snapshot_from_details(&show_external_id, season_number, &details);
        snapshot.provider_payload_json = payload_json;
        Ok(snapshot)
    })
    .await
}

pub(crate) async fn fetch_episode_snapshot(
    settings: &MetadataSettings,
    show_external_id: &str,
    season_number: i32,
    episode_number: i32,
    include_person_details: bool,
) -> Result<StoredMetadataSnapshot, String> {
    let provider = tmdb_provider_settings(settings)?;
    let api_key = tmdb_api_key_from_provider(&provider)?;
    let language = provider.language;
    let show_id = parse_external_id(show_external_id, "tv")?;
    let show_external_id = show_external_id.to_string();
    run_tmdb_blocking(move || {
        let client = TmdbConfiguration::with_api_key(api_key);
        let details = tv_episode_details(
            &client,
            TvEpisodeDetailsParams {
                series_id: show_id,
                season_number,
                episode_number,
                append_to_response: Some("credits".into()),
                language: Some(language.clone()),
            },
        )
        .map_err(|error| {
            format!(
                "TMDB episode lookup for tv:{}:season:{}:episode:{} failed: {}",
                show_external_id,
                season_number,
                episode_number,
                tmdb_api_error(error)
            )
        })?;
        let payload_json = enriched_tmdb_payload_json(
            &client,
            &details,
            &language,
            "null",
            include_person_details,
        );
        let mut snapshot = episode_snapshot_from_details(
            &show_external_id,
            season_number,
            episode_number,
            &details,
        );
        snapshot.provider_payload_json = payload_json;
        Ok(snapshot)
    })
    .await
}

pub(crate) async fn fetch_person_metadata(
    settings: &MetadataSettings,
    external_id: &str,
) -> Result<Option<ProviderMetadataPerson>, String> {
    let provider = tmdb_provider_settings(settings)?;
    let api_key = tmdb_api_key_from_provider(&provider)?;
    let language = provider.language.clone();
    let image_languages = tmdb_include_image_languages(&language);
    let person_id = external_id.trim().parse::<i32>().map_err(|_| {
        format!(
            "TMDB person external id must be numeric, got {}",
            external_id
        )
    })?;

    run_tmdb_blocking(move || {
        let client = TmdbConfiguration::with_api_key(api_key);
        Ok(
            tmdb_cached_person_detail(&client, person_id, &language, &image_languages)
                .and_then(|person| tmdb_person_from_detail(&person, person_id)),
        )
    })
    .await
}

fn parse_external_id(
    external_id: &str,
    media_type: &str,
) -> Result<i32, String> {
    external_id.parse::<i32>().map_err(|_| {
        format!(
            "TMDB {} external id must be numeric, got {:?}",
            media_type, external_id
        )
    })
}

fn tmdb_provider_settings(settings: &MetadataSettings) -> Result<MetadataProviderSettings, String> {
    provider_settings(settings, MetadataProviderId::Tmdb).map_err(|error| format!("TMDB {}", error))
}

fn tmdb_image_url(
    path: &str,
    size: &str,
) -> String {
    format!(
        "{}/{}/{}",
        TMDB_IMAGE_BASE,
        size,
        path.trim_start_matches('/')
    )
}

fn tmdb_season_external_id(
    show_external_id: &str,
    season_number: i32,
) -> String {
    format!("tv:{show_external_id}:season:{season_number}")
}

fn tmdb_episode_external_id(
    show_external_id: &str,
    season_number: i32,
    episode_number: i32,
) -> String {
    format!("tv:{show_external_id}:season:{season_number}:episode:{episode_number}")
}

fn tmdb_api_key_from_provider(
    provider: &crate::config::MetadataProviderSettings
) -> Result<String, String> {
    let api_key = provider.api_key.clone().unwrap_or_default();
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("TMDB is enabled but no API key is configured.".into());
    }

    Ok(api_key.to_string())
}

async fn run_tmdb_blocking<T, F>(operation: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let fresh = crate::metadata::cache_policy::bypassed();
    tokio::task::spawn_blocking(move || crate::metadata::cache_policy::blocking(fresh, operation))
        .await
        .map_err(|error| format!("TMDB request task failed: {}", error))?
}

fn get_tmdb_json(
    client: &TmdbConfiguration,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Value, String> {
    let mut request = client
        .client
        .get(format!("{}/3/{path}", client.base_path))
        .query(query);
    if let Some(api_key) = &client.api_key {
        request = request.query(&[("api_key", &api_key.key)]);
    }
    if let Some(user_agent) = &client.user_agent {
        request = request.header("User-Agent", user_agent);
    }
    request
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.json())
        .map(Value::Object)
        .map_err(|error| error.without_url().to_string())
}

fn localized_tmdb_details(
    client: &TmdbConfiguration,
    path: &str,
    language: &str,
    image_languages: &str,
    append_to_response: &str,
) -> Result<Value, String> {
    // The generated details calls do not expose include_image_language.
    get_tmdb_json(
        client,
        path,
        &[
            ("language", language),
            ("include_image_language", image_languages),
            ("append_to_response", append_to_response),
        ],
    )
}

fn tmdb_api_error<T>(error: TmdbApiError<T>) -> String {
    match error {
        TmdbApiError::Reqwest(error) => error.without_url().to_string(),
        error => error.to_string(),
    }
}

fn enriched_tmdb_payload_json<T: serde::Serialize>(
    client: &TmdbConfiguration,
    details: &T,
    language: &str,
    image_languages: &str,
    include_person_details: bool,
) -> Option<String> {
    let mut payload = serde_json::to_value(details).ok()?;
    enrich_tmdb_collection_payload(client, &mut payload, language);
    if include_person_details {
        enrich_tmdb_people_payload(client, &mut payload, language, image_languages);
    }
    serde_json::to_string(&payload).ok()
}

fn enrich_tmdb_collection_payload(
    client: &TmdbConfiguration,
    payload: &mut Value,
    language: &str,
) {
    let Some(collection_id) = payload
        .get("belongs_to_collection")
        .and_then(|collection| collection.get("id"))
        .and_then(Value::as_i64)
        .and_then(|id| i32::try_from(id).ok())
    else {
        return;
    };
    let Some(mut collection_details) =
        tmdb_cached_collection_detail(client, collection_id, language)
    else {
        return;
    };

    if let (Some(original), Some(detailed)) = (
        payload
            .get("belongs_to_collection")
            .and_then(Value::as_object),
        collection_details.as_object_mut(),
    ) {
        for (key, value) in original {
            let detailed_value_missing = detailed.get(key).map(Value::is_null).unwrap_or(true);
            if detailed_value_missing {
                detailed.insert(key.clone(), value.clone());
            }
        }
    }

    if let Some(map) = payload.as_object_mut() {
        map.insert("belongs_to_collection".into(), collection_details);
    }
}

fn enrich_tmdb_people_payload(
    client: &TmdbConfiguration,
    payload: &mut Value,
    language: &str,
    image_languages: &str,
) {
    let mut person_ids = Vec::new();
    if let Some(cast) = payload
        .get("credits")
        .and_then(|credits| credits.get("cast"))
        .and_then(Value::as_array)
    {
        person_ids.extend(
            cast.iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_i64)),
        );
    }
    for guest_stars in tmdb_guest_star_collections(payload) {
        person_ids.extend(
            guest_stars
                .iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_i64)),
        );
    }
    if let Some(crew) = payload
        .get("credits")
        .and_then(|credits| credits.get("crew"))
        .and_then(Value::as_array)
    {
        person_ids.extend(crew.iter().filter_map(|entry| {
            let job = entry.get("job").and_then(Value::as_str)?;
            matches_important_tmdb_crew_role(job)
                .then(|| entry.get("id").and_then(Value::as_i64))
                .flatten()
        }));
    }

    let mut seen = HashSet::new();
    let people = person_ids
        .into_iter()
        .filter(|id| seen.insert(*id))
        .take(40)
        .filter_map(|id| {
            let person_id = i32::try_from(id).ok()?;
            tmdb_cached_person_detail(client, person_id, language, image_languages)
                .map(|details| (id, details))
        })
        .collect::<Vec<_>>();

    if people.is_empty() {
        return;
    }

    if let Some(credits) = payload.get_mut("credits") {
        for collection_key in ["cast", "crew", "guest_stars"] {
            if let Some(entries) = credits
                .get_mut(collection_key)
                .and_then(Value::as_array_mut)
            {
                for entry in entries {
                    let Some(id) = entry.get("id").and_then(Value::as_i64) else {
                        continue;
                    };
                    let Some((_, person)) = people.iter().find(|(person_id, _)| *person_id == id)
                    else {
                        continue;
                    };
                    if let Some(map) = entry.as_object_mut() {
                        map.insert("koko_person".into(), person.clone());
                    }
                }
            }
        }
    }
    if let Some(entries) = payload.get_mut("guest_stars").and_then(Value::as_array_mut) {
        for entry in entries {
            let Some(id) = entry.get("id").and_then(Value::as_i64) else {
                continue;
            };
            let Some((_, person)) = people.iter().find(|(person_id, _)| *person_id == id) else {
                continue;
            };
            if let Some(map) = entry.as_object_mut() {
                map.insert("koko_person".into(), person.clone());
            }
        }
    }
}

fn tmdb_cached_person_detail(
    client: &TmdbConfiguration,
    person_id: i32,
    language: &str,
    image_languages: &str,
) -> Option<Value> {
    let cache_key = metadata_response_cache_key(
        &MetadataProviderId::Tmdb,
        "person",
        &[
            &person_id.to_string(),
            language,
            image_languages,
        ],
    );
    if let Some(contents) = read_metadata_response_cache_text(&cache_key) {
        if let Ok(value) = serde_json::from_str::<Value>(&contents) {
            return Some(value);
        }
    }

    let mut value = localized_tmdb_details(
        client,
        &format!("person/{person_id}"),
        language,
        image_languages,
        "combined_credits,external_ids,images",
    )
    .ok()?;
    let known_for = tmdb_known_for_from_person_payload(&value);
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "koko_known_for".into(),
            Value::Array(known_for.into_iter().map(Value::String).collect()),
        );
    }

    write_metadata_response_cache_text(&cache_key, &value.to_string());
    Some(value)
}

fn tmdb_cached_collection_detail(
    client: &TmdbConfiguration,
    collection_id: i32,
    language: &str,
) -> Option<Value> {
    let cache_key = metadata_response_cache_key(
        &MetadataProviderId::Tmdb,
        "collection",
        &[
            &collection_id.to_string(),
            language,
        ],
    );
    if let Some(contents) = read_metadata_response_cache_text(&cache_key) {
        if let Ok(value) = serde_json::from_str::<Value>(&contents) {
            return Some(value);
        }
    }

    let details = collection_details(
        client,
        CollectionDetailsParams {
            collection_id,
            language: Some(language.into()),
        },
    )
    .ok()?;
    let value = serde_json::to_value(details).ok()?;
    write_metadata_response_cache_text(&cache_key, &value.to_string());
    Some(value)
}

fn tmdb_known_for_from_person_payload(payload: &Value) -> Vec<String> {
    let Some(combined_credits) = payload.get("combined_credits") else {
        return Vec::new();
    };
    let mut titles = Vec::new();
    for key in ["cast", "crew"] {
        if let Some(entries) = combined_credits.get(key).and_then(Value::as_array) {
            for entry in entries {
                let title =
                    match serde_json::from_value::<response::MultiSearchResult>(entry.clone()) {
                        Ok(response::MultiSearchResult::Movie(movie)) => Some(movie.title),
                        Ok(response::MultiSearchResult::Show(show)) => Some(show.name),
                        _ => None,
                    };
                if let Some(title) = title
                    .map(|title| title.trim().to_owned())
                    .filter(|title| !title.is_empty())
                {
                    if !titles.contains(&title) {
                        titles.push(title);
                    }
                }
                if titles.len() >= 8 {
                    return titles;
                }
            }
        }
    }
    titles
}

fn matches_important_tmdb_crew_role(role: &str) -> bool {
    matches!(
        role,
        "Director"
            | "Writer"
            | "Screenplay"
            | "Story"
            | "Creator"
            | "Executive Producer"
            | "Producer"
            | "Original Music Composer"
            | "Composer"
            | "Director of Photography"
    )
}

fn search_result_from_value(item: &Value) -> Option<MetadataSearchResult> {
    use response::MultiSearchResult;
    let (id, media_type, title, date, overview, poster, backdrop) =
        match MultiSearchResult::deserialize(item).ok()? {
            MultiSearchResult::Movie(item) => (
                item.id,
                "movie",
                item.title,
                item.release_date,
                item.overview,
                item.poster_path,
                item.backdrop_path,
            ),
            MultiSearchResult::Show(item) => (
                item.id,
                "tv",
                item.name,
                item.first_air_date,
                item.overview,
                item.poster_path,
                item.backdrop_path,
            ),
            MultiSearchResult::Other => return None,
        };
    let title = title.trim().to_string();
    if title.is_empty() {
        return None;
    }
    Some(MetadataSearchResult {
        provider_id: MetadataProviderId::Tmdb,
        external_id: id.to_string(),
        media_type: media_type.into(),
        title,
        overview: overview.filter(|value| !value.trim().is_empty()),
        artwork_url: poster
            .filter(|value| !value.trim().is_empty())
            .map(|path| tmdb_image_url(&path, "w500")),
        backdrop_url: backdrop
            .filter(|value| !value.trim().is_empty())
            .map(|path| tmdb_image_url(&path, "w1280")),
        release_year: extract_release_year(date),
        score: None,
        track_count: None,
    })
}

fn movie_search_result_from_object(item: MovieListItem) -> Option<MetadataSearchResult> {
    let external_id = item.id?.to_string();
    let title = item
        .title
        .as_deref()
        .or(item.original_title.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)?;
    Some(MetadataSearchResult {
        provider_id: MetadataProviderId::Tmdb,
        external_id,
        media_type: "movie".into(),
        title,
        overview: item
            .overview
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
        artwork_url: item
            .poster_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|path| tmdb_image_url(path, "w500")),
        backdrop_url: item
            .backdrop_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|path| tmdb_image_url(path, "w1280")),
        release_year: item
            .release_date
            .and_then(|value| extract_release_year(Some(value))),
        score: None,
        track_count: None,
    })
}

fn movie_snapshot_from_details(
    external_id: &str,
    details: &Value,
) -> StoredMetadataSnapshot {
    let field = |key| details.get(key).and_then(Value::as_str);
    StoredMetadataSnapshot {
        provider_id: MetadataProviderId::Tmdb,
        external_id: external_id.to_string(),
        media_type: Some("movie".into()),
        title: field("title").map(ToOwned::to_owned),
        overview: text_field(details, "overview"),
        artwork_url: field("poster_path").map(|path| tmdb_image_url(path, "w500")),
        backdrop_url: field("backdrop_path").map(|path| tmdb_image_url(path, "w1280")),
        release_year: extract_release_year(field("release_date").map(ToOwned::to_owned)),
        locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.to_string(),
        provider_locale_key: None,
        provider_payload_json: serde_json::to_string(details).ok(),
    }
}

fn tv_snapshot_from_details(
    external_id: &str,
    details: &Value,
) -> StoredMetadataSnapshot {
    let field = |key| details.get(key).and_then(Value::as_str);
    StoredMetadataSnapshot {
        provider_id: MetadataProviderId::Tmdb,
        external_id: external_id.to_string(),
        media_type: Some("tv".into()),
        title: field("name").map(ToOwned::to_owned),
        overview: text_field(details, "overview"),
        artwork_url: field("poster_path").map(|path| tmdb_image_url(path, "w500")),
        backdrop_url: field("backdrop_path").map(|path| tmdb_image_url(path, "w1280")),
        release_year: extract_release_year(field("first_air_date").map(ToOwned::to_owned)),
        locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.to_string(),
        provider_locale_key: None,
        provider_payload_json: serde_json::to_string(details).ok(),
    }
}

fn season_snapshot_from_details(
    show_external_id: &str,
    season_number: i32,
    details: &TvSeasonDetails,
) -> StoredMetadataSnapshot {
    StoredMetadataSnapshot {
        provider_id: MetadataProviderId::Tmdb,
        external_id: tmdb_season_external_id(show_external_id, season_number),
        media_type: Some("tv_season".into()),
        title: details.name.clone(),
        overview: details
            .overview
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
        artwork_url: details
            .poster_path
            .as_deref()
            .map(|path| tmdb_image_url(path, "w500")),
        backdrop_url: None,
        release_year: details
            .air_date
            .clone()
            .and_then(|value| extract_release_year(Some(value))),
        locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.to_string(),
        provider_locale_key: None,
        provider_payload_json: serde_json::to_string(details).ok(),
    }
}

fn episode_snapshot_from_details(
    show_external_id: &str,
    season_number: i32,
    episode_number: i32,
    details: &TvEpisodeDetails,
) -> StoredMetadataSnapshot {
    StoredMetadataSnapshot {
        provider_id: MetadataProviderId::Tmdb,
        external_id: tmdb_episode_external_id(show_external_id, season_number, episode_number),
        media_type: Some("tv_episode".into()),
        title: details.name.clone(),
        overview: details
            .overview
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
        artwork_url: details
            .still_path
            .as_deref()
            .map(|path| tmdb_image_url(path, "w780")),
        backdrop_url: None,
        release_year: details
            .air_date
            .clone()
            .and_then(|value| extract_release_year(Some(value))),
        locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.to_string(),
        provider_locale_key: None,
        provider_payload_json: serde_json::to_string(details).ok(),
    }
}

pub(crate) fn metadata_details(snapshot: &StoredMetadataSnapshot) -> ProviderMetadataDetails {
    let Some(payload) = snapshot
        .provider_payload_json
        .as_deref()
        .and_then(|payload| serde_json::from_str::<Value>(payload).ok())
    else {
        return ProviderMetadataDetails::default();
    };

    let trailer = tmdb_trailer_entry(&payload);
    ProviderMetadataDetails {
        external_ids: tmdb_external_ids(&payload, snapshot),
        tagline: text_field(&payload, "tagline"),
        logo_url: tmdb_logo_url(&payload),
        genres: tmdb_genres(&payload),
        rating: payload.get("vote_average").and_then(Value::as_f64),
        content_rating: tmdb_content_rating(&payload),
        trailer_title: trailer
            .and_then(|entry| entry.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
        trailer_url: trailer
            .and_then(|entry| {
                entry
                    .get("site")
                    .and_then(Value::as_str)
                    .zip(entry.get("key").and_then(Value::as_str))
            })
            .and_then(|(site, key)| youtube_watch_url(site, key)),
        collections: tmdb_collections(&payload),
        people: tmdb_people(&payload),
        ..ProviderMetadataDetails::default()
    }
}

fn tmdb_external_ids(
    payload: &Value,
    snapshot: &StoredMetadataSnapshot,
) -> Vec<ProviderExternalId> {
    let mut external_ids = Vec::new();
    push_external_id(&mut external_ids, "tmdb", Some(&snapshot.external_id));
    extend_tmdb_external_ids_from_value(&mut external_ids, payload);
    if let Some(ids) = payload.get("external_ids") {
        extend_tmdb_external_ids_from_value(&mut external_ids, ids);
    }
    external_ids
}

fn extend_tmdb_external_ids_from_value(
    external_ids: &mut Vec<ProviderExternalId>,
    value: &Value,
) {
    let Ok(ids) = serde_json::from_value::<response::ExternalIds>(value.clone()) else {
        return;
    };
    for (source, id) in [
        ("imdb", ids.imdb_id),
        ("thetvdb", ids.tvdb_id.map(|id| id.to_string())),
        ("wikidata", ids.wikidata_id),
        ("facebook", ids.facebook_id),
        ("instagram", ids.instagram_id),
        ("twitter", ids.twitter_id),
        ("youtube", ids.youtube_id),
        ("tiktok", ids.tiktok_id),
        ("freebase", ids.freebase_id),
        ("freebase_mid", ids.freebase_mid),
        ("tvrage", ids.tvrage_id.map(|id| id.to_string())),
    ] {
        push_external_id(external_ids, source, id.as_deref());
    }
}

fn push_external_id(
    external_ids: &mut Vec<ProviderExternalId>,
    source: &str,
    external_id: Option<&str>,
) {
    let Some(external_id) = external_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    let Some(source) = normalize_external_id_source(source) else {
        return;
    };
    if external_ids
        .iter()
        .any(|existing| existing.source == source && existing.external_id == external_id)
    {
        return;
    }
    external_ids.push(ProviderExternalId {
        source,
        external_id: external_id.to_string(),
    });
}

pub(crate) async fn cache_person_assets(
    snapshot: &StoredMetadataSnapshot,
    data_dir: &str,
) -> Result<StoredMetadataSnapshot, String> {
    let Some(payload_json) = snapshot.provider_payload_json.as_deref() else {
        return Ok(snapshot.clone());
    };
    let mut payload =
        serde_json::from_str::<Value>(payload_json).map_err(|error| error.to_string())?;
    cache_tmdb_people_payload_images(&mut payload, snapshot, data_dir).await?;

    let mut next_snapshot = snapshot.clone();
    next_snapshot.provider_payload_json = Some(payload.to_string());
    Ok(next_snapshot)
}

async fn cache_tmdb_people_payload_images(
    payload: &mut Value,
    snapshot: &StoredMetadataSnapshot,
    data_dir: &str,
) -> Result<(), String> {
    if let Some(credits) = payload.get_mut("credits") {
        for collection_key in ["cast", "crew", "guest_stars"] {
            let Some(entries) = credits
                .get_mut(collection_key)
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            cache_tmdb_people_entries_images(entries, snapshot, data_dir).await;
        }
    }
    if let Some(entries) = payload.get_mut("guest_stars").and_then(Value::as_array_mut) {
        cache_tmdb_people_entries_images(entries, snapshot, data_dir).await;
    }
    Ok(())
}

async fn cache_tmdb_people_entries_images(
    entries: &mut [Value],
    snapshot: &StoredMetadataSnapshot,
    data_dir: &str,
) {
    for entry in entries {
        let Some(external_id) = person_external_id(entry) else {
            continue;
        };
        let image_url = entry
            .get("koko_person")
            .and_then(|person| person.get("profile_path"))
            .or_else(|| entry.get("profile_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(|path| {
                if path.starts_with("http://") || path.starts_with("https://") {
                    path.to_string()
                } else {
                    tmdb_image_url(path, "w185")
                }
            });
        let Some(image_url) = image_url else {
            continue;
        };
        let person_dir = managed_metadata_asset_dir(
            data_dir,
            snapshot.provider_id.clone(),
            &external_id,
            Some("person"),
            &snapshot.locale_key,
        );
        let cache_key = format!("{}_profile", snapshot.provider_id.as_storage_value());
        let Some(path) = try_cache_item_artwork(&image_url, &person_dir, &cache_key).await else {
            continue;
        };
        let cached_path = metadata_asset_db_path(data_dir, &path);
        if let Some(map) = entry.as_object_mut() {
            map.insert(
                "koko_cached_image_path".into(),
                Value::String(cached_path.clone()),
            );
            if let Some(person) = map.get_mut("koko_person").and_then(Value::as_object_mut) {
                person.insert("koko_cached_image_path".into(), Value::String(cached_path));
            }
        }
    }
}

fn tmdb_trailer_entry(payload: &Value) -> Option<&Value> {
    payload
        .get("videos")
        .and_then(|videos| videos.get("results"))
        .and_then(Value::as_array)
        .and_then(|videos| {
            videos
                .iter()
                .find(|video| {
                    video.get("site").and_then(Value::as_str) == Some("YouTube")
                        && video.get("type").and_then(Value::as_str) == Some("Trailer")
                        && video
                            .get("official")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                })
                .or_else(|| {
                    videos.iter().find(|video| {
                        video.get("site").and_then(Value::as_str) == Some("YouTube")
                            && video.get("type").and_then(Value::as_str) == Some("Trailer")
                    })
                })
                .or_else(|| {
                    videos
                        .iter()
                        .find(|video| video.get("site").and_then(Value::as_str) == Some("YouTube"))
                })
        })
}

fn youtube_watch_url(
    site: &str,
    key: &str,
) -> Option<String> {
    site.eq_ignore_ascii_case("YouTube")
        .then(|| key.trim())
        .filter(|key| !key.is_empty())
        .and_then(crate::metadata::youtube_watch_url)
}

fn tmdb_logo_url(payload: &Value) -> Option<String> {
    payload
        .get("images")
        .and_then(|images| images.get("logos"))
        .and_then(Value::as_array)
        .and_then(|logos| {
            preferred_image_url_by_format(logos.iter().filter_map(|logo| {
                logo.get("file_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .map(|path| tmdb_image_url(path, "w500"))
            }))
        })
}

fn tmdb_genres(payload: &Value) -> Vec<String> {
    payload
        .get("genres")
        .and_then(Value::as_array)
        .map(|genres| {
            genres
                .iter()
                .filter_map(|genre| genre.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn tmdb_content_rating(payload: &Value) -> Option<String> {
    payload
        .get("release_dates")
        .and_then(|release_dates| release_dates.get("results"))
        .and_then(Value::as_array)
        .and_then(|countries| {
            countries
                .iter()
                .find(|country| country.get("iso_3166_1").and_then(Value::as_str) == Some("US"))
                .or_else(|| countries.first())
        })
        .and_then(|country| country.get("release_dates"))
        .and_then(Value::as_array)
        .and_then(|dates| {
            dates.iter().find_map(|date| {
                date.get("certification")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
            })
        })
        .or_else(|| {
            payload
                .get("content_ratings")
                .and_then(|ratings| ratings.get("results"))
                .and_then(Value::as_array)
                .and_then(|ratings| {
                    ratings
                        .iter()
                        .find(|rating| {
                            rating.get("iso_3166_1").and_then(Value::as_str) == Some("US")
                        })
                        .or_else(|| ratings.first())
                })
                .and_then(|rating| rating.get("rating"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
        })
}

fn tmdb_collections(payload: &Value) -> Vec<ProviderMetadataCollection> {
    let Some(collection) = payload.get("belongs_to_collection") else {
        return Vec::new();
    };
    let Some(external_id) = collection.get("id").and_then(Value::as_i64) else {
        return Vec::new();
    };
    let Some(name) = collection
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return Vec::new();
    };

    vec![ProviderMetadataCollection {
        external_id: external_id.to_string(),
        name: Some(name.to_string()),
        overview: text_field(collection, "overview"),
        artwork_url: collection
            .get("poster_path")
            .and_then(Value::as_str)
            .map(|path| tmdb_image_url(path, "w500")),
        backdrop_url: collection
            .get("backdrop_path")
            .and_then(Value::as_str)
            .map(|path| tmdb_image_url(path, "w1280")),
        theme_song_url: None,
    }]
}

fn tmdb_guest_star_collections(payload: &Value) -> Vec<&Vec<Value>> {
    let mut collections = Vec::new();
    if let Some(guest_stars) = payload.get("guest_stars").and_then(Value::as_array) {
        collections.push(guest_stars);
    }
    if let Some(guest_stars) = payload
        .get("credits")
        .and_then(|credits| credits.get("guest_stars"))
        .and_then(Value::as_array)
    {
        collections.push(guest_stars);
    }
    collections
}

fn tmdb_people(payload: &Value) -> Vec<ProviderMetadataPerson> {
    let Some(credits) = payload.get("credits") else {
        let mut people = Vec::new();
        extend_tmdb_guest_stars(&mut people, payload);
        return sort_and_dedupe_people(people);
    };

    let mut people = Vec::new();
    if let Some(cast) = credits.get("cast").and_then(Value::as_array) {
        people.extend(cast.iter().enumerate().filter_map(|(index, entry)| {
            let name = person_name(entry)?;
            Some(ProviderMetadataPerson {
                external_id: person_external_id(entry),
                external_ids: tmdb_person_external_ids(entry, None),
                name,
                known_for: tmdb_person_known_for(entry),
                biography: tmdb_person_detail(entry, "biography"),
                gender: tmdb_person_gender(entry),
                birthday: tmdb_person_detail(entry, "birthday"),
                deathday: tmdb_person_detail(entry, "deathday"),
                birth_place: tmdb_person_detail(entry, "place_of_birth"),
                role: Some("Actor".into()),
                department: Some("Cast".into()),
                character_name: text_field(entry, "character"),
                profile_url: person_external_id(entry)
                    .map(|id| format!("https://www.themoviedb.org/person/{id}")),
                image_url: entry
                    .get("profile_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|path| tmdb_image_url(path, "w185")),
                cached_image_path: text_field(entry, "koko_cached_image_path"),
                sort_order: entry
                    .get("order")
                    .and_then(Value::as_i64)
                    .and_then(|order| i32::try_from(order).ok())
                    .unwrap_or_else(|| i32::try_from(index).unwrap_or(i32::MAX)),
            })
        }));
    }

    extend_tmdb_guest_stars(&mut people, payload);

    if let Some(crew) = credits.get("crew").and_then(Value::as_array) {
        let mut crew_order = 10_000;
        people.extend(crew.iter().filter_map(|entry| {
            let job = text_field(entry, "job")?;
            if !matches_important_tmdb_crew_role(&job) {
                return None;
            }
            let name = person_name(entry)?;
            let sort_order = crew_order;
            crew_order += 1;
            Some(ProviderMetadataPerson {
                external_id: person_external_id(entry),
                external_ids: tmdb_person_external_ids(entry, None),
                name,
                known_for: tmdb_person_known_for(entry),
                biography: tmdb_person_detail(entry, "biography"),
                gender: tmdb_person_gender(entry),
                birthday: tmdb_person_detail(entry, "birthday"),
                deathday: tmdb_person_detail(entry, "deathday"),
                birth_place: tmdb_person_detail(entry, "place_of_birth"),
                role: Some(job),
                department: text_field(entry, "department").or_else(|| Some("Crew".into())),
                character_name: None,
                profile_url: person_external_id(entry)
                    .map(|id| format!("https://www.themoviedb.org/person/{id}")),
                image_url: entry
                    .get("profile_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|path| tmdb_image_url(path, "w185")),
                cached_image_path: text_field(entry, "koko_cached_image_path"),
                sort_order,
            })
        }));
    }

    sort_and_dedupe_people(people)
}

fn extend_tmdb_guest_stars(
    people: &mut Vec<ProviderMetadataPerson>,
    payload: &Value,
) {
    let mut guest_order = 5_000;
    for guest_stars in tmdb_guest_star_collections(payload) {
        people.extend(guest_stars.iter().filter_map(|entry| {
            let name = person_name(entry)?;
            let sort_order = entry
                .get("order")
                .and_then(Value::as_i64)
                .and_then(|order| i32::try_from(order).ok())
                .map(|order| 5_000 + order)
                .unwrap_or_else(|| {
                    let sort_order = guest_order;
                    guest_order += 1;
                    sort_order
                });
            Some(ProviderMetadataPerson {
                external_id: person_external_id(entry),
                external_ids: tmdb_person_external_ids(entry, None),
                name,
                known_for: tmdb_person_known_for(entry),
                biography: tmdb_person_detail(entry, "biography"),
                gender: tmdb_person_gender(entry),
                birthday: tmdb_person_detail(entry, "birthday"),
                deathday: tmdb_person_detail(entry, "deathday"),
                birth_place: tmdb_person_detail(entry, "place_of_birth"),
                role: Some("Guest Star".into()),
                department: Some("Cast".into()),
                character_name: text_field(entry, "character"),
                profile_url: person_external_id(entry)
                    .map(|id| format!("https://www.themoviedb.org/person/{id}")),
                image_url: entry
                    .get("profile_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|path| tmdb_image_url(path, "w185")),
                cached_image_path: text_field(entry, "koko_cached_image_path"),
                sort_order,
            })
        }));
    }
}

fn tmdb_person_from_detail(
    person: &Value,
    fallback_id: i32,
) -> Option<ProviderMetadataPerson> {
    let name = person_name(person)?;
    let fallback_id_string = fallback_id.to_string();
    Some(ProviderMetadataPerson {
        external_id: person_external_id(person).or_else(|| Some(fallback_id_string.clone())),
        external_ids: tmdb_person_external_ids(person, Some(&fallback_id_string)),
        name,
        known_for: person
            .get("koko_known_for")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        biography: text_field(person, "biography"),
        gender: tmdb_person_gender_from_value(person),
        birthday: text_field(person, "birthday"),
        deathday: text_field(person, "deathday"),
        birth_place: text_field(person, "place_of_birth"),
        role: None,
        department: None,
        character_name: None,
        profile_url: person_external_id(person)
            .or_else(|| Some(fallback_id.to_string()))
            .map(|id| format!("https://www.themoviedb.org/person/{id}")),
        image_url: person
            .get("profile_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|path| tmdb_image_url(path, "w185")),
        cached_image_path: text_field(person, "koko_cached_image_path"),
        sort_order: 0,
    })
}

fn tmdb_person_external_ids(
    value: &Value,
    fallback_external_id: Option<&str>,
) -> Vec<ProviderExternalId> {
    let details = value.get("koko_person");
    let mut external_ids = Vec::new();
    let primary_external_id = person_external_id(value)
        .or_else(|| details.and_then(person_external_id))
        .or_else(|| fallback_external_id.map(ToOwned::to_owned));
    push_external_id(&mut external_ids, "tmdb", primary_external_id.as_deref());

    if fallback_external_id.is_some() {
        extend_tmdb_external_ids_from_value(&mut external_ids, value);
    }
    if let Some(ids) = value.get("external_ids") {
        extend_tmdb_external_ids_from_value(&mut external_ids, ids);
    }
    if let Some(details) = details {
        extend_tmdb_external_ids_from_value(&mut external_ids, details);
        if let Some(ids) = details.get("external_ids") {
            extend_tmdb_external_ids_from_value(&mut external_ids, ids);
        }
    }
    external_ids
}

fn tmdb_person_detail(
    credit: &Value,
    key: &str,
) -> Option<String> {
    credit
        .get("koko_person")
        .and_then(|person| person.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn tmdb_person_gender(credit: &Value) -> Option<String> {
    let gender = credit
        .get("koko_person")
        .and_then(|person| person.get("gender"))
        .and_then(Value::as_i64)?;
    tmdb_gender_label(gender)
}

fn tmdb_person_gender_from_value(person: &Value) -> Option<String> {
    let gender = person.get("gender").and_then(Value::as_i64)?;
    tmdb_gender_label(gender)
}

fn tmdb_gender_label(gender: i64) -> Option<String> {
    match gender {
        1 => Some("Female".into()),
        2 => Some("Male".into()),
        3 => Some("Non-binary".into()),
        _ => None,
    }
}

fn tmdb_person_known_for(credit: &Value) -> Vec<String> {
    credit
        .get("koko_person")
        .and_then(|person| person.get("koko_known_for"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .take(8)
                .collect()
        })
        .unwrap_or_default()
}

fn person_name(value: &Value) -> Option<String> {
    serde_json::from_value::<response::PersonIdentity>(value.clone())
        .ok()?
        .name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

fn person_external_id(value: &Value) -> Option<String> {
    serde_json::from_value::<response::PersonIdentity>(value.clone())
        .ok()?
        .id
        .map(|id| id.to_string())
}

fn text_field(
    value: &Value,
    key: &str,
) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn sort_and_dedupe_people(people: Vec<ProviderMetadataPerson>) -> Vec<ProviderMetadataPerson> {
    let mut seen = HashSet::new();
    let mut people = people
        .into_iter()
        .filter(|person| {
            let key = format!(
                "{}:{}:{}",
                person.external_id.as_deref().unwrap_or(""),
                person.name.to_ascii_lowercase(),
                person.role.as_deref().unwrap_or("")
            );
            seen.insert(key)
        })
        .collect::<Vec<_>>();
    people.sort_by(|left, right| {
        left.sort_order
            .cmp(&right.sort_order)
            .then_with(|| left.department.cmp(&right.department))
            .then_with(|| left.name.cmp(&right.name))
    });
    people.truncate(80);
    people
}

#[cfg(test)]
mod tests {
    fn mock_tmdb_response(
        body: serde_json::Value
    ) -> (
        super::TmdbConfiguration,
        std::thread::JoinHandle<reqwest::Url>,
    ) {
        use std::io::{
            BufRead,
            BufReader,
            Write,
        };
        use std::time::Duration;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = super::TmdbConfiguration::with_api_key("test-key");
        client.base_path = format!("http://{}", listener.local_addr().unwrap());
        client.client = tmdb_client::apis::configuration::Client::builder()
            .timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
            .unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = BufReader::new(&mut stream);
            let mut line = String::new();
            assert_ne!(request.read_line(&mut line).unwrap(), 0);
            let target = line.split_whitespace().nth(1).unwrap();
            let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
            loop {
                line.clear();
                if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                 {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            url
        });
        (client, server)
    }

    #[test]
    fn tmdb_multi_search_keeps_show_year_and_ignores_other_media() {
        let (client, server) = mock_tmdb_response(serde_json::json!({"results": [
            {"media_type": "person", "id": 1, "name": "Person"},
            {"media_type": "tv", "id": 2, "name": "A & B", "first_air_date": "2020-04-01"}
        ]}));
        let results = super::search_tmdb(&client, "A & B", "fr-FR").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "A & B");
        assert_eq!(results[0].release_year, Some(2020));
        let url = server.join().unwrap();
        assert_eq!(url.path(), "/3/search/multi");
        assert_eq!(
            url.query_pairs()
                .collect::<std::collections::BTreeMap<_, _>>(),
            [
                ("api_key".into(), "test-key".into()),
                ("include_adult".into(), "false".into()),
                ("language".into(), "fr-FR".into()),
                ("page".into(), "1".into()),
                ("query".into(), "A & B".into())
            ]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn tmdb_localized_details_preserve_image_languages_and_appended_metadata() {
        let (client, server) = mock_tmdb_response(serde_json::json!({
            "name": "Une série",
            "first_air_date": "2020-01-01",
            "external_ids": {"tvdb_id": 1234},
            "images": {"logos": [{"file_path": "/fr.svg", "file_type": ".svg"}]}
        }));
        let images = super::tmdb_include_image_languages("fr-FR");
        let details = super::localized_tmdb_details(
            &client,
            "tv/42",
            "fr-FR",
            &images,
            "images,external_ids",
        )
        .unwrap();
        let snapshot = super::tv_snapshot_from_details("42", &details);
        assert_eq!(snapshot.title.as_deref(), Some("Une série"));
        assert_eq!(snapshot.release_year, Some(2020));
        let metadata = super::metadata_details(&snapshot);
        assert_eq!(
            metadata.logo_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/fr.svg")
        );
        assert!(
            metadata
                .external_ids
                .iter()
                .any(|id| id.source == "thetvdb" && id.external_id == "1234")
        );
        let url = server.join().unwrap();
        assert_eq!(url.path(), "/3/tv/42");
        assert_eq!(
            url.query_pairs()
                .collect::<std::collections::BTreeMap<_, _>>(),
            [
                ("api_key".into(), "test-key".into()),
                ("append_to_response".into(), "images,external_ids".into()),
                ("include_image_language".into(), "fr,null".into()),
                ("language".into(), "fr-FR".into())
            ]
            .into_iter()
            .collect()
        );
    }
    #[tokio::test]
    async fn blocking_tmdb_requests_inherit_the_refresh_cache_policy() {
        let bypassed = crate::metadata::cache_policy::fresh(async {
            super::run_tmdb_blocking(|| Ok(crate::metadata::cache_policy::bypassed()))
                .await
                .unwrap()
        })
        .await;
        assert!(bypassed);
        assert!(!crate::metadata::cache_policy::bypassed());
    }
    #[test]
    fn response_fields_are_selected_by_endpoint_type() {
        let movie = serde_json::json!({
            "media_type": "movie",
            "id": 1,
            "title": "Movie",
            "name": "Wrong",
            "release_date": "2000-01-01",
            "first_air_date": "1900-01-01"
        });
        let show = serde_json::json!({
            "media_type": "tv",
            "id": 2,
            "title": "Wrong",
            "name": "Show",
            "release_date": "1900-01-01",
            "first_air_date": "2020-01-01"
        });
        let movie = super::search_result_from_value(&movie).unwrap();
        let show = super::search_result_from_value(&show).unwrap();
        assert_eq!(
            (movie.title.as_str(), movie.release_year),
            ("Movie", Some(2000))
        );
        assert_eq!(
            (show.title.as_str(), show.release_year),
            ("Show", Some(2020))
        );
        assert_eq!(
            super::person_name(&serde_json::json!({
                "fullName": "Invented"
            })),
            None
        );
        assert_eq!(
            super::person_external_id(&serde_json::json!({
                "peopleId": 42
            })),
            None
        );
        let mut ids = Vec::new();
        super::extend_tmdb_external_ids_from_value(
            &mut ids,
            &serde_json::json!({
                "made_up_id": "wrong",
                "imdb_id": "tt1234567"
            }),
        );
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].source, "imdb");
    }
    use super::{
        metadata_details,
        metadata_item_kind,
        tmdb_logo_url,
    };
    use crate::config::MetadataProviderId;
    use crate::metadata::{
        MetadataItemKind,
        StoredMetadataSnapshot,
    };
    use serde_json::json;

    #[test]
    fn tmdb_logo_url_prefers_svg_over_png() {
        let payload = json!({
            "images": {
                "logos": [
                    { "file_path": "/logo.png" },
                    { "file_path": "/logo.svg" }
                ]
            }
        });

        assert_eq!(
            tmdb_logo_url(&payload).as_deref(),
            Some("https://image.tmdb.org/t/p/w500/logo.svg")
        );
    }

    #[test]
    fn tmdb_logo_url_falls_back_to_png_when_svg_missing() {
        let payload = json!({
            "images": {
                "logos": [
                    { "file_path": "/logo.jpg" },
                    { "file_path": "/logo.png" }
                ]
            }
        });

        assert_eq!(
            tmdb_logo_url(&payload).as_deref(),
            Some("https://image.tmdb.org/t/p/w500/logo.png")
        );
    }

    #[test]
    fn tmdb_metadata_item_kind_uses_exact_provider_media_types() {
        assert_eq!(metadata_item_kind(Some("movie")), MetadataItemKind::Movie);
        assert_eq!(metadata_item_kind(Some("tv")), MetadataItemKind::Show);
        assert_eq!(
            metadata_item_kind(Some("tv_season")),
            MetadataItemKind::Season
        );
        assert_eq!(
            metadata_item_kind(Some("tv_episode")),
            MetadataItemKind::Episode
        );
        assert_eq!(metadata_item_kind(Some("person")), MetadataItemKind::Person);
        assert_eq!(metadata_item_kind(Some("series")), MetadataItemKind::Item);
        assert_eq!(metadata_item_kind(Some("people")), MetadataItemKind::Item);
    }

    #[test]
    fn tmdb_metadata_details_collects_known_external_ids() {
        let snapshot = StoredMetadataSnapshot {
            provider_id: MetadataProviderId::Tmdb,
            external_id: "603".into(),
            media_type: Some("movie".into()),
            title: Some("The Matrix".into()),
            overview: None,
            artwork_url: None,
            backdrop_url: None,
            release_year: Some(1999),
            locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.into(),
            provider_locale_key: Some("en-US".into()),
            provider_payload_json: Some(
                json!({
                    "imdb_id": "tt0133093",
                    "external_ids": {
                        "wikidata_id": "Q83495",
                        "facebook_id": "thematrixmovie",
                        "freebase_mid": "/m/0f2y0"
                    }
                })
                .to_string(),
            ),
        };

        let details = metadata_details(&snapshot);

        assert!(
            details
                .external_ids
                .iter()
                .any(|id| { id.source == "tmdb" && id.external_id == "603" })
        );
        assert!(
            details
                .external_ids
                .iter()
                .any(|id| { id.source == "imdb" && id.external_id == "tt0133093" })
        );
        assert!(
            details
                .external_ids
                .iter()
                .any(|id| { id.source == "wikidata" && id.external_id == "Q83495" })
        );
        assert!(
            details
                .external_ids
                .iter()
                .any(|id| { id.source == "facebook" && id.external_id == "thematrixmovie" })
        );
        assert!(
            details
                .external_ids
                .iter()
                .any(|id| { id.source == "freebase_mid" && id.external_id == "/m/0f2y0" })
        );
    }

    #[test]
    fn tmdb_metadata_details_use_shallow_credit_people_without_person_detail_payload() {
        let snapshot = StoredMetadataSnapshot {
            provider_id: MetadataProviderId::Tmdb,
            external_id: "603".into(),
            media_type: Some("movie".into()),
            title: Some("The Matrix".into()),
            overview: None,
            artwork_url: None,
            backdrop_url: None,
            release_year: Some(1999),
            locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.into(),
            provider_locale_key: Some("en-US".into()),
            provider_payload_json: Some(
                json!({
                    "credits": {
                        "cast": [
                            {
                                "cast_id": 7,
                                "credit_id": "52fe425bc3a36847f80181c7",
                                "id": 6384,
                                "name": "Keanu Reeves",
                                "character": "Neo",
                                "order": 0,
                                "profile_path": "/keanu.jpg"
                            }
                        ],
                        "crew": []
                    }
                })
                .to_string(),
            ),
        };

        let details = metadata_details(&snapshot);

        assert_eq!(details.people.len(), 1);
        assert_eq!(details.people[0].name, "Keanu Reeves");
        assert_eq!(details.people[0].biography, None);
        assert_eq!(details.people[0].external_id.as_deref(), Some("6384"));
        assert_eq!(details.people[0].character_name.as_deref(), Some("Neo"));
    }

    #[test]
    fn tmdb_people_include_external_ids_from_person_detail_payload() {
        let snapshot = StoredMetadataSnapshot {
            provider_id: MetadataProviderId::Tmdb,
            external_id: "603".into(),
            media_type: Some("movie".into()),
            title: Some("The Matrix".into()),
            overview: None,
            artwork_url: None,
            backdrop_url: None,
            release_year: Some(1999),
            locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.into(),
            provider_locale_key: Some("en-US".into()),
            provider_payload_json: Some(
                json!({
                    "credits": {
                        "cast": [
                            {
                                "id": 6384,
                                "name": "Keanu Reeves",
                                "character": "Neo",
                                "order": 0,
                                "koko_person": {
                                    "id": 6384,
                                    "name": "Keanu Reeves",
                                    "external_ids": {
                                        "imdb_id": "nm0000206",
                                        "wikidata_id": "Q43416",
                                        "freebase_mid": "/m/01vvycq"
                                    }
                                }
                            }
                        ],
                        "crew": []
                    }
                })
                .to_string(),
            ),
        };

        let details = metadata_details(&snapshot);

        assert_eq!(details.people.len(), 1);
        assert!(
            details.people[0]
                .external_ids
                .iter()
                .any(|id| { id.source == "tmdb" && id.external_id == "6384" })
        );
        assert!(
            details.people[0]
                .external_ids
                .iter()
                .any(|id| { id.source == "imdb" && id.external_id == "nm0000206" })
        );
        assert!(
            details.people[0]
                .external_ids
                .iter()
                .any(|id| { id.source == "wikidata" && id.external_id == "Q43416" })
        );
        assert!(
            details.people[0]
                .external_ids
                .iter()
                .any(|id| { id.source == "freebase_mid" && id.external_id == "/m/01vvycq" })
        );
        assert!(
            !details.people[0]
                .external_ids
                .iter()
                .any(|id| id.source == "cast" || id.source == "credit")
        );
    }

    #[test]
    fn tmdb_metadata_details_include_episode_guest_stars_as_shallow_people() {
        let snapshot = StoredMetadataSnapshot {
            provider_id: MetadataProviderId::Tmdb,
            external_id: "tv:1396:season:1:episode:1".into(),
            media_type: Some("tv_episode".into()),
            title: Some("Pilot".into()),
            overview: None,
            artwork_url: None,
            backdrop_url: None,
            release_year: Some(2008),
            locale_key: crate::metadata::DEFAULT_METADATA_LOCALE.into(),
            provider_locale_key: Some("en-US".into()),
            provider_payload_json: Some(
                json!({
                    "guest_stars": [
                        {
                            "id": 1111,
                            "name": "Guest One",
                            "character": "Episode Character",
                            "order": 2,
                            "profile_path": "/guest-one.jpg"
                        }
                    ],
                    "credits": {
                        "cast": [],
                        "crew": [],
                        "guest_stars": [
                            {
                                "id": 2222,
                                "name": "Guest Two",
                                "character": "Another Character",
                                "order": 1,
                                "profile_path": "/guest-two.jpg"
                            }
                        ]
                    }
                })
                .to_string(),
            ),
        };

        let details = metadata_details(&snapshot);

        assert_eq!(details.people.len(), 2);
        assert_eq!(details.people[0].name, "Guest Two");
        assert_eq!(details.people[0].role.as_deref(), Some("Guest Star"));
        assert_eq!(details.people[0].department.as_deref(), Some("Cast"));
        assert_eq!(
            details.people[0].character_name.as_deref(),
            Some("Another Character")
        );
        assert_eq!(details.people[0].biography, None);
        assert_eq!(
            details.people[0].image_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w185/guest-two.jpg")
        );
        assert_eq!(details.people[1].name, "Guest One");
        assert_eq!(details.people[1].role.as_deref(), Some("Guest Star"));
    }
}
