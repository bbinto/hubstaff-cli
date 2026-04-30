use crate::client::HubstaffClient;
use crate::error::CliError;
use serde_json::Value;
use std::collections::HashMap;

/// Known AI tool name patterns (case-insensitive substring match against app/URL name).
const AI_TOOL_PATTERNS: &[&str] = &[
    "claude",
    "chatgpt",
    "copilot",
    "cursor",
    "gemini",
    "perplexity",
    "codeium",
    "tabnine",
    "windsurf",
    "grok",
    "mistral",
    "openai",
    "devin",
    "v0.dev",
    "supermaven",
    "amazon q",
    "bard",
    "phind",
    "replit",
];

fn is_ai_tool(name: &str) -> bool {
    let lower = name.to_lowercase();
    AI_TOOL_PATTERNS.iter().any(|p| lower.contains(p))
}

fn format_hm(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    format!("{h}h {m:02}m")
}

/// Convert Unix seconds to ISO 8601 date string (YYYY-MM-DD).
/// Uses the civil date algorithm by Howard Hinnant.
#[allow(clippy::cast_possible_wrap)]
fn unix_secs_to_date(secs: u64) -> String {
    let z = secs as i64 / 86_400 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 {
        yoe + era * 400 + 1
    } else {
        yoe + era * 400
    };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Returns date range chunks, each at most 14 days (API limit for tool_usages/daily).
/// Chunks are ordered oldest → newest.
fn date_range_chunks(days: u32) -> Vec<(String, String)> {
    const API_MAX_DAYS: u32 = 14;
    let capped = days.min(30);
    let now = crate::time::now_secs();
    let mut chunks = Vec::new();
    let mut remaining = capped;
    let mut end_secs = now;

    while remaining > 0 {
        let chunk = remaining.min(API_MAX_DAYS);
        let start_secs = end_secs.saturating_sub(u64::from(chunk) * 86_400);
        chunks.push((unix_secs_to_date(start_secs), unix_secs_to_date(end_secs)));
        end_secs = start_secs;
        remaining -= chunk;
    }

    chunks.reverse();
    chunks
}

/// Fetch all pages of a paginated endpoint, collecting every JSON array in each response.
/// Also collects side-loaded arrays (e.g. `users`) alongside the main data key.
fn fetch_all(
    client: &mut HubstaffClient,
    path: &str,
    base_params: &[(&str, &str)],
) -> Result<HashMap<String, Vec<Value>>, CliError> {
    let mut collected: HashMap<String, Vec<Value>> = HashMap::new();
    let mut current: HashMap<String, String> = base_params
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    current
        .entry("page_limit".to_string())
        .or_insert_with(|| "500".to_string());

    loop {
        let resp = client.request_json("GET", path, &current, None)?;

        if let Some(obj) = resp.as_object() {
            for (key, val) in obj {
                if key == "pagination" {
                    continue;
                }
                if let Some(arr) = val.as_array() {
                    collected
                        .entry(key.clone())
                        .or_default()
                        .extend(arr.iter().cloned());
                }
            }
        }

        let next = resp
            .pointer("/pagination/next_page_start_id")
            .and_then(Value::as_u64);

        match next {
            Some(id) => {
                current.insert("page_start_id".to_string(), id.to_string());
            }
            None => break,
        }
    }

    Ok(collected)
}

pub fn ai_usage(
    client: &mut HubstaffClient,
    org_id: u64,
    team_name: Option<&str>,
    days: u32,
    flat: bool,
) -> Result<(), CliError> {
    if days == 0 {
        return Err(CliError::Config("--days must be at least 1".to_string()));
    }
    let empty: Vec<Value> = Vec::new();

    // ── 1. Find team(s) ─────────────────────────────────────────────────────
    let teams_data = fetch_all(client, &format!("/organizations/{org_id}/teams"), &[])?;
    let all_teams = teams_data.get("teams").unwrap_or(&empty);

    let selected_teams: Vec<&Value> = match team_name {
        Some(name) => {
            let lower = name.to_lowercase();
            let team = all_teams
                .iter()
                .find(|t| t["name"].as_str().map_or(false, |n| n.to_lowercase() == lower))
                .or_else(|| {
                    all_teams.iter().find(|t| {
                        t["name"].as_str().map_or(false, |n| n.to_lowercase().contains(&lower))
                    })
                })
                .ok_or_else(|| {
                    let available: Vec<_> =
                        all_teams.iter().filter_map(|t| t["name"].as_str()).collect();
                    if available.is_empty() {
                        CliError::Config("no teams found in organization".to_string())
                    } else {
                        CliError::Config(format!(
                            "team '{}' not found. Available teams: {}",
                            name,
                            available.join(", ")
                        ))
                    }
                })?;
            vec![team]
        }
        None => {
            if all_teams.is_empty() {
                println!("No teams found in organization.");
                return Ok(());
            }
            all_teams.iter().collect()
        }
    };

    // ── 2. Fetch activity + tool usage data once (org-wide) ──────────────────
    let capped_days = days.min(30);
    let chunks = date_range_chunks(days);
    let date_from = chunks.first().map_or_else(String::new, |(s, _)| s.clone());
    let date_to = chunks.last().map_or_else(String::new, |(_, e)| e.clone());

    let mut org_total_tracked: HashMap<u64, u64> = HashMap::new();
    let mut org_ai_tracked: HashMap<u64, u64> = HashMap::new();

    for (start, stop) in &chunks {
        let act_data = fetch_all(
            client,
            &format!("/organizations/{org_id}/activities/daily"),
            &[("date[start]", start.as_str()), ("date[stop]", stop.as_str())],
        )?;
        if let Some(activities) = act_data.get("daily_activities") {
            for a in activities {
                let uid = a["user_id"].as_u64().unwrap_or(0);
                let t = a["tracked"].as_u64().unwrap_or(0);
                *org_total_tracked.entry(uid).or_insert(0) += t;
            }
        }

        let tools_data = fetch_all(
            client,
            &format!("/organizations/{org_id}/tool_usages/daily"),
            &[("date[start]", start.as_str()), ("date[stop]", stop.as_str())],
        )?;
        if let Some(usages) = tools_data.get("daily_tool_usages") {
            for usage in usages {
                let uid = usage["user_id"].as_u64().unwrap_or(0);
                let tool_name = usage["name"].as_str().unwrap_or("");
                if is_ai_tool(tool_name) {
                    let t = usage["tracked"].as_u64().unwrap_or(0);
                    *org_ai_tracked.entry(uid).or_insert(0) += t;
                }
            }
        }
    }

    let days_note = if capped_days < days {
        format!(" (showing last {capped_days}d)")
    } else {
        String::new()
    };

    // ── 3. Collect members from each selected team ───────────────────────────
    // In flat mode we deduplicate across teams; otherwise we preserve per-team order.
    let mut all_members: Vec<(u64, String)> = Vec::new();
    let mut seen_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();

    let mut per_team: Vec<(String, Vec<(u64, String)>)> = Vec::new();

    for team in &selected_teams {
        let team_id = team["id"]
            .as_u64()
            .ok_or_else(|| CliError::Config("team response missing 'id' field".to_string()))?;
        let team_display = team["name"].as_str().unwrap_or("Unknown").to_string();

        let members_data = fetch_all(
            client,
            &format!("/teams/{team_id}/members"),
            &[("include", "users")],
        )?;

        let team_members = members_data.get("team_members").unwrap_or(&empty);
        if team_members.is_empty() {
            if !flat {
                println!("Team '{team_display}' has no members.");
            }
            continue;
        }

        let mut name_map: HashMap<u64, String> = HashMap::new();
        if let Some(users) = members_data.get("users") {
            for user in users {
                if let (Some(id), Some(name)) = (user["id"].as_u64(), user["name"].as_str()) {
                    name_map.insert(id, name.to_string());
                }
            }
        }

        let members: Vec<(u64, String)> = team_members
            .iter()
            .filter_map(|m| {
                let uid = m["user_id"].as_u64()?;
                let name = name_map.get(&uid).cloned().unwrap_or_else(|| format!("User #{uid}"));
                Some((uid, name))
            })
            .collect();

        if flat {
            for (uid, name) in &members {
                if seen_ids.insert(*uid) {
                    all_members.push((*uid, name.clone()));
                }
            }
        } else {
            per_team.push((team_display, members));
        }
    }

    // ── 4a. Flat view: single table sorted by AI hours desc ──────────────────
    if flat {
        all_members.sort_by(|(a_uid, _), (b_uid, _)| {
            let a_total = org_total_tracked.get(a_uid).copied().unwrap_or(0);
            let b_total = org_total_tracked.get(b_uid).copied().unwrap_or(0);
            let a_ai = org_ai_tracked.get(a_uid).copied().unwrap_or(0);
            let b_ai = org_ai_tracked.get(b_uid).copied().unwrap_or(0);
            // Sort by AI % descending; members with no tracked time sort last
            let a_pct = if a_total > 0 { a_ai as f64 / a_total as f64 } else { -1.0 };
            let b_pct = if b_total > 0 { b_ai as f64 / b_total as f64 } else { -1.0 };
            b_pct.partial_cmp(&a_pct).unwrap_or(std::cmp::Ordering::Equal)
        });

        println!("AI Tools Usage  ({date_from} → {date_to}, {capped_days}d{days_note})");

        let name_col_w = all_members
            .iter()
            .map(|(_, n)| n.len())
            .max()
            .unwrap_or(6)
            .max("Member".len());

        let sep_len = name_col_w + 2 + 10 + 2 + 10 + 2 + 7;
        let sep: String = "─".repeat(sep_len);

        println!("{sep}");
        println!(
            "{:<name_col_w$}  {:>10}  {:>10}  {:>7}",
            "Member", "Total", "AI Tools", "AI %",
            name_col_w = name_col_w,
        );
        println!("{sep}");

        for (uid, name) in &all_members {
            let total = org_total_tracked.get(uid).copied().unwrap_or(0);
            let ai = org_ai_tracked.get(uid).copied().unwrap_or(0);

            #[allow(clippy::cast_precision_loss)]
            let pct = if total > 0 {
                format!("{:.1}%", ai as f64 / total as f64 * 100.0)
            } else {
                "-".to_string()
            };

            println!(
                "{:<name_col_w$}  {:>10}  {:>10}  {:>7}",
                name,
                format_hm(total),
                format_hm(ai),
                pct,
                name_col_w = name_col_w,
            );
        }

        println!("{sep}");
        return Ok(());
    }

    // ── 4b. Per-team view ────────────────────────────────────────────────────
    for (i, (team_display, members)) in per_team.iter().enumerate() {
        if i > 0 {
            println!();
        }

        println!("Team: {team_display}  ({date_from} → {date_to}, {capped_days}d{days_note})");

        let name_col_w = members
            .iter()
            .map(|(_, n)| n.len())
            .max()
            .unwrap_or(6)
            .max("Member".len());

        let sep_len = name_col_w + 2 + 10 + 2 + 10 + 2 + 7;
        let sep: String = "─".repeat(sep_len);

        println!("{sep}");
        println!(
            "{:<name_col_w$}  {:>10}  {:>10}  {:>7}",
            "Member", "Total", "AI Tools", "AI %",
            name_col_w = name_col_w,
        );
        println!("{sep}");

        let mut team_total: u64 = 0;
        let mut team_ai: u64 = 0;

        for (uid, name) in members {
            let total = org_total_tracked.get(uid).copied().unwrap_or(0);
            let ai = org_ai_tracked.get(uid).copied().unwrap_or(0);
            team_total += total;
            team_ai += ai;

            #[allow(clippy::cast_precision_loss)]
            let pct = if total > 0 {
                format!("{:.1}%", ai as f64 / total as f64 * 100.0)
            } else {
                "-".to_string()
            };

            println!(
                "{:<name_col_w$}  {:>10}  {:>10}  {:>7}",
                name,
                format_hm(total),
                format_hm(ai),
                pct,
                name_col_w = name_col_w,
            );
        }

        println!("{sep}");

        #[allow(clippy::cast_precision_loss)]
        let team_pct = if team_total > 0 {
            format!("{:.1}%", team_ai as f64 / team_total as f64 * 100.0)
        } else {
            "-".to_string()
        };

        println!(
            "{:<name_col_w$}  {:>10}  {:>10}  {:>7}",
            "Team total",
            format_hm(team_total),
            format_hm(team_ai),
            team_pct,
            name_col_w = name_col_w,
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_secs_to_date_known_values() {
        // 2024-01-01 00:00:00 UTC = 1704067200
        assert_eq!(unix_secs_to_date(1_704_067_200), "2024-01-01");
        // 1970-01-01 = epoch
        assert_eq!(unix_secs_to_date(0), "1970-01-01");
        // 2000-03-01
        assert_eq!(unix_secs_to_date(951_868_800), "2000-03-01");
    }

    #[test]
    fn is_ai_tool_matches_patterns() {
        assert!(is_ai_tool("Claude Desktop"));
        assert!(is_ai_tool("chat.openai.com"));
        assert!(is_ai_tool("Cursor IDE"));
        assert!(is_ai_tool("GitHub Copilot"));
        assert!(!is_ai_tool("Slack"));
        assert!(!is_ai_tool("Google Chrome"));
    }

    #[test]
    fn date_range_chunks_single_chunk_for_small_range() {
        let chunks = date_range_chunks(7);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn date_range_chunks_two_chunks_for_15_days() {
        let chunks = date_range_chunks(15);
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn date_range_chunks_capped_at_30() {
        let chunks_30 = date_range_chunks(30);
        let chunks_60 = date_range_chunks(60);
        assert_eq!(chunks_30.len(), chunks_60.len());
    }
}
