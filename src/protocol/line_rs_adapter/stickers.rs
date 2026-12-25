use std::collections::HashMap;

use line_rs::Value;

use crate::domain::StickerPack;

use super::mapper::non_empty_trimmed;

const MAX_DISCOVERED_STICKER_PACKS: usize = 24;

fn default_version_for_package(package_id: &str) -> &'static str {
    if matches!(package_id, "1" | "2" | "3" | "4") {
        "100"
    } else {
        "1"
    }
}

fn value_to_non_empty_id(val: &Value) -> Option<String> {
    if let Some(s) = non_empty_trimmed(val) {
        return Some(s);
    }
    val.as_i64().filter(|&n| n > 0).map(|n| n.to_string())
}

fn value_to_positive_version(val: &Value) -> Option<String> {
    if let Some(n) = val.as_i64() {
        return (n > 0).then(|| n.to_string());
    }
    if let Some(s) = non_empty_trimmed(val) {
        if let Ok(parsed) = s.parse::<i64>() {
            return (parsed > 0).then(|| parsed.to_string());
        }
        return Some(s);
    }
    None
}

pub(super) fn is_valid_package_id(pkg_id: &str) -> bool {
    !pkg_id.is_empty() && pkg_id.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn merge_pack_candidates(
    out: &mut Vec<(String, String, String)>,
    seen: &mut HashMap<String, usize>,
    incoming: Vec<(String, String, String)>,
) {
    for (pkg_id, title, version) in incoming {
        if !is_valid_package_id(&pkg_id) {
            continue;
        }
        if let Some(&idx) = seen.get(&pkg_id) {
            if out[idx].1.is_empty() && !title.is_empty() {
                out[idx].1 = title;
            }
            if out[idx].2.is_empty() && !version.is_empty() {
                out[idx].2 = version;
            }
        } else if out.len() < MAX_DISCOVERED_STICKER_PACKS {
            let idx = out.len();
            seen.insert(pkg_id.clone(), idx);
            out.push((pkg_id, title, version));
        }
    }
}

/// Extract `(package_id, fallback_title, version)` tuples from `ShopService` responses:
/// - `ProductSummaryList` (`productList` or raw numeric field `"1"`),
/// - `PurchaseRecordList` (`purchaseRecords` or raw numeric `"1"` with nested `productDetail`/`"1"`).
pub(super) fn extract_shop_pack_candidates(val: &Value) -> Vec<(String, String, String)> {
    let mut lists: Vec<&[Value]> = Vec::new();
    if let Some(list) = val["productList"].as_list() {
        lists.push(list);
    }
    if let Some(list) = val["purchaseRecords"].as_list() {
        lists.push(list);
    }
    if lists.is_empty() {
        if let Some(list) = val["1"].as_list() {
            lists.push(list);
        } else if let Some(list) = val.as_list() {
            lists.push(list);
        }
    }

    let mut raw_entries: Vec<(String, String, Option<String>)> = Vec::new();
    for list in lists {
        for item in list {
            let prod = if !item["productDetail"].is_null() {
                &item["productDetail"]
            } else if value_to_non_empty_id(&item["id"]).is_none()
                && value_to_non_empty_id(&item["1"]).is_none()
                && item["1"].as_struct().is_some()
            {
                &item["1"]
            } else {
                item
            };

            let Some(pkg_id) = value_to_non_empty_id(&prod["id"])
                .or_else(|| value_to_non_empty_id(&prod["1"]))
                .filter(|id| is_valid_package_id(id))
            else {
                continue;
            };
            let title = non_empty_trimmed(&prod["name"])
                .or_else(|| non_empty_trimmed(&prod["11"]))
                .unwrap_or_default();
            let explicit_version = value_to_positive_version(&prod["latestVersion"])
                .or_else(|| value_to_positive_version(&prod["21"]))
                .or_else(|| value_to_positive_version(&prod["version"]))
                .or_else(|| value_to_positive_version(&prod["23"]));

            raw_entries.push((pkg_id, title, explicit_version));
        }
    }

    let mut out: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (pkg_id, title, ver) in raw_entries {
        if let Some(&idx) = seen.get(&pkg_id) {
            if out[idx].1.is_empty() && !title.is_empty() {
                out[idx].1 = title;
            }
            if out[idx].2.is_none() && ver.is_some() {
                out[idx].2 = ver;
            }
        } else if out.len() < MAX_DISCOVERED_STICKER_PACKS {
            let idx = out.len();
            seen.insert(pkg_id.clone(), idx);
            out.push((pkg_id, title, ver));
        }
    }

    out.into_iter()
        .map(|(pkg_id, title, ver)| {
            let resolved_ver =
                ver.unwrap_or_else(|| default_version_for_package(&pkg_id).to_string());
            (pkg_id, title, resolved_ver)
        })
        .collect()
}

/// Parse LINE CDN `productInfo.meta` JSON into a [`StickerPack`].
pub(super) fn parse_product_info_meta(
    json: &str,
    package_id: &str,
    fallback_title: &str,
    version: &str,
) -> Option<StickerPack> {
    let root: serde_json::Value = serde_json::from_str(json).ok()?;
    let stickers_arr = root.get("stickers")?.as_array()?;
    let mut sticker_ids: Vec<String> = Vec::with_capacity(stickers_arr.len());
    for entry in stickers_arr {
        let Some(id_val) = entry.get("id") else {
            continue;
        };
        let id_str = if let Some(n) = id_val.as_u64() {
            n.to_string()
        } else if let Some(n) = id_val.as_i64().filter(|&v| v > 0) {
            n.to_string()
        } else if let Some(s) = id_val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            s.to_string()
        } else {
            continue;
        };
        if !id_str.is_empty() {
            sticker_ids.push(id_str);
        }
    }
    if sticker_ids.is_empty() {
        return None;
    }

    let title_from_meta = match root.get("title") {
        Some(serde_json::Value::Object(map)) => map
            .get("th")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                map.get("en")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                map.values()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .find(|s| !s.is_empty())
            })
            .map(str::to_string),
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    };

    let title = title_from_meta
        .or_else(|| {
            let trimmed = fallback_title.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .unwrap_or_else(|| format!("แพ็กเกจ #{package_id}"));

    let stkopt = match root
        .get("stickerResourceType")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_uppercase())
        .as_deref()
    {
        Some("ANIMATION_SOUND" | "SOUND_ANIMATION") => Some("AS".to_string()),
        Some("ANIMATION") => Some("A".to_string()),
        Some("SOUND") => Some("S".to_string()),
        Some("POPUP_SOUND") => Some("PS".to_string()),
        Some("POPUP") => Some("P".to_string()),
        Some("NAME_TEXT") => Some("T".to_string()),
        Some("PER_STICKER_TEXT") => Some("CT".to_string()),
        Some("STATIC") => None,
        _ => {
            let has_anim = root
                .get("hasAnimation")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let has_sound = root
                .get("hasSound")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match (has_anim, has_sound) {
                (true, true) => Some("AS".to_string()),
                (true, false) => Some("A".to_string()),
                (false, true) => Some("S".to_string()),
                (false, false) => None,
            }
        }
    };

    let effective_version = if version.trim().is_empty() {
        default_version_for_package(package_id).to_string()
    } else {
        version.trim().to_string()
    };

    Some(StickerPack {
        package_id: package_id.to_string(),
        title,
        version: effective_version,
        stkopt,
        sticker_ids,
    })
}
