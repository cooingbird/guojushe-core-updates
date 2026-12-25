use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const GROUP_ORDER: [&str; 9] = [
    "theme",
    "setting",
    "background",
    "art_style",
    "gender",
    "status",
    "days",
    "sort",
    "content_type",
];

fn jstr(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn group_key_for_type(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "category_dim_theme" | "theme" => Some("theme"),
        "category_dim_role" | "setting" => Some("setting"),
        "category_dim_epoch" | "background" => Some("background"),
        "category_dim_art_style" | "art_style" => Some("art_style"),
        "gender" => Some("gender"),
        "update_status" => Some("status"),
        "online_time" | "days" => Some("days"),
        "sort" => Some("sort"),
        "content_type" | "contentType" => Some("content_type"),
        _ => None,
    }
}

fn canonical_label(key: &str) -> &'static str {
    match key {
        "theme" => "主题",
        "setting" => "设定",
        "background" => "背景",
        "art_style" => "画风",
        "gender" => "受众",
        "status" => "状态",
        "days" => "上架时间",
        "sort" => "排序",
        "content_type" => "类型",
        _ => "",
    }
}

fn canonical_option_id(key: &str, raw: &str) -> String {
    let s = raw.trim();
    match key {
        "days" => match s {
            "7" => "days_7".into(),
            "14" => "days_14".into(),
            "30" => "days_30".into(),
            "90" => "days_90".into(),
            other => other.to_string(),
        },
        "gender" => match s {
            "男频" | "男" | "gender_male" => "1".into(),
            "女频" | "女" | "gender_female" => "0".into(),
            other => other.to_string(),
        },
        _ => s.to_string(),
    }
}

fn canonical_filter_value(key: &str, raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("all") || s == "全部" {
        return None;
    }
    let mapped = match key {
        "gender" => match s {
            "男频" | "男" | "1" | "gender_male" => "1",
            "女频" | "女" | "0" | "gender_female" => "0",
            other => other,
        },
        "status" => match s {
            "系列完结" | "update_status_1" => "update_status_1",
            "当季完结" | "update_status_2" => "update_status_2",
            "连载中" | "update_status_3" => "update_status_3",
            other => other,
        },
        "days" => match s {
            "7" | "7天内上新" | "days_7" => "days_7",
            "14" | "14天内上新" | "days_14" => "days_14",
            "30" | "30天内上新" | "days_30" => "days_30",
            "90" | "90天内上新" | "days_90" => "days_90",
            other => other,
        },
        "sort" => match s {
            "最新上架" | "online_time" => "online_time",
            "最高热度" | "最热" | "hot_score" => "hot_score",
            "最高收藏" | "hot_collect" => "hot_collect",
            other => other,
        },
        "content_type" => match s {
            "系列剧" | "content_type_1" => "content_type_1",
            other => other,
        },
        _ => s,
    };
    Some(mapped.to_string())
}

pub fn normalize_genre(raw: &str) -> (&'static str, &'static str) {
    match raw.trim() {
        "comic_series" => ("comic_series", "comic_series"),
        "ai_series" => ("ai_series", "ai_series"),
        "" | "all" => ("default", ""),
        _ => ("default", "short_play"),
    }
}

pub fn valid_series_id(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty() && s.len() <= 30 && s.bytes().all(|b| b.is_ascii_digit())
}

fn genre_values(genre_value: &str) -> Value {
    if genre_value.trim().is_empty() {
        json!([])
    } else {
        json!([genre_value])
    }
}

pub fn options_body(scene: &str, genre_value: &str) -> Value {
    json!({
        "filter_ids": "",
        "req_scene": scene,
        "offset": 0,
        "limit": 1,
        "need_selector_panel": true,
        "req_type": "default",
        "client_req_type": 3,
        "select_items": {
            "category_dim_epoch": [],
            "online_time": [],
            "gender": [],
            "category_dim_role": [],
            "genre": genre_values(genre_value),
            "sort": [],
            "category_dim_theme": [],
            "update_status": [],
            "content_type": []
        },
        "session_id": ""
    })
}

struct GroupAcc {
    key: String,
    options: Vec<(String, String)>,
    seen: HashSet<String>,
}

fn normalize_options_data(data: &Value) -> Result<Value, String> {
    let rows = data["selector_rows"].as_array().cloned().unwrap_or_default();
    let mut groups: Vec<GroupAcc> = Vec::new();
    for row in rows {
        let Some(key) = group_key_for_type(&jstr(&row["type"])) else {
            continue;
        };
        if key == "status" {
            continue;
        }
        let idx = match groups.iter().position(|g| g.key == key) {
            Some(i) => i,
            None => {
                let options = vec![("".to_string(), "全部".to_string())];
                groups.push(GroupAcc {
                    key: key.to_string(),
                    options,
                    seen: HashSet::new(),
                });
                groups.len() - 1
            }
        };
        let items = row["items"].as_array().cloned().unwrap_or_default();
        for item in items {
            let name = jstr(&item["name"]);
            let name = if name.trim().is_empty() {
                jstr(&item["show_name"])
            } else {
                name
            };
            let name = name.trim().to_string();
            if name.is_empty() {
                continue;
            }
            let raw_id = jstr(&item["id"]);
            let raw_id = if raw_id.trim().is_empty() {
                jstr(&item["selector_item_id"])
            } else {
                raw_id
            };
            let raw_id = raw_id.trim().to_string();
            let id = if name == "不限" || name.starts_with("全部") || raw_id.eq_ignore_ascii_case("all") {
                String::new()
            } else if raw_id.is_empty() {
                continue;
            } else {
                canonical_option_id(key, &raw_id)
            };
            if id.is_empty() {
                continue;
            }
            let group = &mut groups[idx];
            if group.seen.insert(id.clone()) {
                group.options.push((id, name));
            }
        }
    }

    // sort 组固定补全，即使上游没有返回 sort 行也保留。
    let sort_options = || {
        vec![
            ("".into(), "全部".into()),
            ("online_time".into(), "最新上架".into()),
            ("hot_score".into(), "最高热度".into()),
            ("hot_collect".into(), "最高收藏".into()),
        ]
    };
    if let Some(group) = groups.iter_mut().find(|g| g.key == "sort") {
        group.options = sort_options();
    } else {
        groups.push(GroupAcc {
            key: "sort".into(),
            options: sort_options(),
            seen: HashSet::new(),
        });
    }

    // 状态组固定补全官方三项，上游 options 未返回 update_status_2 时也能筛当季完结。
    let status_options = || {
        vec![
            ("".into(), "全部".into()),
            ("update_status_1".into(), "系列完结".into()),
            ("update_status_2".into(), "当季完结".into()),
            ("update_status_3".into(), "连载中".into()),
        ]
    };
    if let Some(group) = groups.iter_mut().find(|g| g.key == "status") {
        group.options = status_options();
    } else {
        groups.push(GroupAcc {
            key: "status".into(),
            options: status_options(),
            seen: HashSet::new(),
        });
    }

    let mut out_groups = Vec::new();
    for key in GROUP_ORDER {
        let Some(group) = groups.iter().find(|g| g.key == key) else {
            continue;
        };
        if key != "sort" && group.options.len() <= 1 {
            continue;
        }
        let options: Vec<Value> = group
            .options
            .iter()
            .map(|(id, label)| json!({ "id": id, "label": label }))
            .collect();
        out_groups.push(json!({
            "key": group.key,
            "label": canonical_label(key),
            "options": options,
        }));
    }

    Ok(json!({
        "genres": [
            { "id": "comic_series", "label": "漫剧" },
            { "id": "ai_series", "label": "AI剧" },
            { "id": "short_play", "label": "真人剧" }
        ],
        "groups": out_groups,
    }))
}

pub fn normalize_options(data: &Value) -> Result<Value, String> {
    normalize_options_data(data)
}

pub fn parse_string_list(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |raw: &str| {
        let s = raw.trim();
        if !s.is_empty() && !out.iter().any(|x: &String| x == s) {
            out.push(s.to_string());
        }
    };
    match value {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push(s);
                }
            }
        }
        Some(Value::String(s)) => {
            for part in s.split(',') {
                push(part);
            }
        }
        _ => {}
    }
    out
}

pub fn parse_selected(value: Option<&Value>) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    let Some(obj) = value.and_then(|v| v.as_object()) else {
        return out;
    };
    for (key, raw) in obj {
        let mut vals = Vec::new();
        let mut push = |s: &str| {
            let t = s.trim();
            if !t.is_empty() && !vals.iter().any(|x: &String| x == t) {
                vals.push(t.to_string());
            }
        };
        match raw {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        push(s);
                    }
                }
            }
            Value::String(s) => {
                for part in s.split(',') {
                    push(part);
                }
            }
            _ => {}
        }
        if !vals.is_empty() {
            out.insert(key.clone(), vals);
        }
    }
    out
}

fn mapped_values(selected: &HashMap<String, Vec<String>>, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(vals) = selected.get(key) {
        for raw in vals {
            if let Some(v) = canonical_filter_value(key, raw) {
                if !out.iter().any(|x| x == &v) {
                    out.push(v);
                }
            }
        }
    }
    out
}

pub fn list_body(
    scene: &str,
    genre_value: &str,
    selected: &HashMap<String, Vec<String>>,
    filter_ids: &[String],
    offset: i32,
    limit: i32,
    session: &str,
) -> Value {
    let theme = mapped_values(selected, "theme");
    let setting = mapped_values(selected, "setting");
    let background = mapped_values(selected, "background");
    let art_style = mapped_values(selected, "art_style");
    let gender = mapped_values(selected, "gender");
    let status = mapped_values(selected, "status");
    let days = mapped_values(selected, "days");
    let sort = mapped_values(selected, "sort");
    let content_type = mapped_values(selected, "content_type");
    let mut ids: Vec<String> = filter_ids
        .iter()
        .filter(|s| valid_series_id(s))
        .cloned()
        .collect();
    if ids.len() > 180 {
        let drop = ids.len() - 180;
        ids.drain(0..drop);
    }
    let mut select = Map::new();
    select.insert("genre".into(), genre_values(genre_value));
    select.insert("category_dim_theme".into(), json!(theme));
    select.insert("category_dim_role".into(), json!(setting));
    select.insert("category_dim_epoch".into(), json!(background));
    select.insert("category_dim_art_style".into(), json!(art_style));
    select.insert("sort".into(), json!(sort));
    select.insert("gender".into(), json!(gender));
    select.insert("update_status".into(), json!(status));
    select.insert("online_time".into(), json!(days));
    select.insert("content_type".into(), json!(content_type));

    json!({
        "filter_ids": ids.join(","),
        "req_scene": scene,
        "offset": offset.max(0),
        "limit": limit.clamp(1, 30),
        "need_selector_panel": false,
        "req_type": "only_content",
        "client_req_type": 3,
        "select_items": Value::Object(select),
        "session_id": session,
    })
}

pub fn next_cursor(current: i32, consumed: i32, declared: Option<i64>) -> i32 {
    if consumed <= 0 {
        return current;
    }
    let fallback = (current as i64).saturating_add(consumed as i64);
    let declared = declared.unwrap_or(fallback);
    let next = if declared > current as i64 {
        declared
    } else {
        fallback
    };
    next.clamp(0, i32::MAX as i64) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_options_with_status_sort_and_drops_single() {
        let data = json!({
            "selector_rows": [
                { "type": "genre", "items": [{ "selector_item_id": "short_play", "show_name": "真人剧" }] },
                { "type": "category_dim_theme", "items": [
                    { "selector_item_id": "cate_1", "show_name": "爱情" },
                    { "selector_item_id": "cate_2", "show_name": "悬疑" }
                ] },
                { "type": "update_status", "items": [
                    { "selector_item_id": "update_status_1", "show_name": "系列完结" },
                    { "selector_item_id": "update_status_3", "show_name": "连载中" }
                ] },
                { "type": "content_type", "items": [{ "selector_item_id": "content_type_1", "show_name": "系列剧" }] },
                { "type": "online_time", "items": [
                    { "selector_item_id": "days_7", "show_name": "7天内上新" },
                    { "selector_item_id": "days_30", "show_name": "30天内上新" }
                ] }
            ]
        });
        let out = normalize_options(&data).unwrap();
        let groups = out["groups"].as_array().unwrap();
        let keys: Vec<&str> = groups.iter().map(|g| g["key"].as_str().unwrap()).collect();
        assert_eq!(keys, vec!["theme", "status", "days", "sort", "content_type"]);
        let status = groups.iter().find(|g| g["key"] == "status").unwrap();
        assert_eq!(status["options"].as_array().unwrap().len(), 4);
        assert_eq!(status["options"][1]["id"], "update_status_1");
        assert_eq!(status["options"][1]["label"], "系列完结");
        assert_eq!(status["options"][2]["id"], "update_status_2");
        assert_eq!(status["options"][2]["label"], "当季完结");
        assert_eq!(status["options"][3]["id"], "update_status_3");
        assert_eq!(status["options"][3]["label"], "连载中");
        let sort = groups.iter().find(|g| g["key"] == "sort").unwrap();
        assert_eq!(sort["options"].as_array().unwrap().len(), 4);
        assert_eq!(sort["options"][0]["label"], "全部");
        let content_type = groups.iter().find(|g| g["key"] == "content_type").unwrap();
        assert_eq!(content_type["label"], "类型");
        assert_eq!(content_type["options"][1]["id"], "content_type_1");
        assert_eq!(content_type["options"][1]["label"], "系列剧");
    }

    #[test]
    fn list_body_maps_selected_and_keeps_default_sort() {
        let mut selected = HashMap::new();
        selected.insert("theme".to_string(), vec!["cate_1".into(), "cate_2".into()]);
        selected.insert("status".to_string(), vec!["系列完结".into(), "当季完结".into()]);
        selected.insert("days".to_string(), vec!["7".into()]);
        selected.insert("content_type".to_string(), vec!["系列剧".into()]);
        let body = list_body(
            "default",
            "short_play",
            &selected,
            &["123".into(), "bad".into()],
            12,
            12,
            "",
        );
        assert_eq!(body["select_items"]["category_dim_theme"], json!(["cate_1", "cate_2"]));
        assert_eq!(body["select_items"]["update_status"], json!(["update_status_1", "update_status_2"]));
        assert!(body["select_items"]["creation_status"].is_null());
        assert_eq!(body["select_items"]["online_time"], json!(["days_7"]));
        assert_eq!(body["select_items"]["content_type"], json!(["content_type_1"]));
        assert_eq!(body["select_items"]["sort"], json!([]));
        assert_eq!(body["filter_ids"], "123");
        assert_eq!(body["offset"], 12);
    }

    #[test]
    fn all_genre_uses_empty_genre_array() {
        let (scene, genre) = normalize_genre("all");
        assert_eq!(scene, "default");
        assert_eq!(genre, "");
        let body = list_body(
            scene,
            genre,
            &HashMap::new(),
            &[],
            0,
            12,
            "",
        );
        assert_eq!(body["select_items"]["genre"], json!([]));
        assert_eq!(body["select_items"]["update_status"], json!([]));
        assert_eq!(body["select_items"]["content_type"], json!([]));
        let opts = options_body(scene, genre);
        assert_eq!(opts["select_items"]["genre"], json!([]));
        assert_eq!(opts["select_items"]["update_status"], json!([]));
        assert_eq!(opts["select_items"]["content_type"], json!([]));
    }
}
