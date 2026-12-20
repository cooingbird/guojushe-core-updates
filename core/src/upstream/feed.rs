use super::account::Account;
use super::content::{Content, Page, Series};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

const MAX_SESSIONS: usize = 48;
const SESSION_TTL: Duration = Duration::from_secs(600);
const DEFAULT_LIMIT: usize = 12;
const MAX_LIMIT: usize = 30;

const HOT_ALL: [&str; 5] = [
    "ranklist_hot_play_sc",
    "ranklist_hot_search_sc",
    "ranklist_chase_update",
    "ranklist_must_watch",
    "ranklist_followed",
];
const HOT_COMIC: [&str; 2] = ["comic_series_hot_play", "comic_series_hot_search"];
const HOT_HUMAN: [&str; 4] = [
    "human_hot_play",
    "human_hot_search",
    "human_must_watch",
    "human_followed",
];
const HOT_AI: [&str; 4] = [
    "ai_playlet_hot_play",
    "ai_playlet_hot_search",
    "ai_playlet_must_watch",
    "ai_playlet_followed",
];

#[derive(Clone)]
struct SessionEntry {
    inner: Arc<tokio::sync::Mutex<FeedSession>>,
    at: Instant,
}

pub struct FeedManager {
    sessions: Mutex<HashMap<String, SessionEntry>>,
}

impl FeedManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
        })
    }

    fn prune(map: &mut HashMap<String, SessionEntry>) {
        let now = Instant::now();
        map.retain(|_, e| now.duration_since(e.at) < SESSION_TTL);
        while map.len() >= MAX_SESSIONS {
            let oldest = map
                .iter()
                .min_by_key(|(_, e)| e.at)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    map.remove(&k);
                }
                None => break,
            }
        }
    }

    pub async fn page(
        &self,
        content: &Arc<Content>,
        acct: &Arc<Account>,
        cookie: &str,
        params: &Value,
    ) -> Result<Value, String> {
        let typ = normalize_type(params["type"].as_str().unwrap_or("all"));
        let playlist = normalize_playlist(params["playlist"].as_str().unwrap_or("recommend"));
        let limit = params["limit"]
            .as_u64()
            .map(|n| (n as usize).clamp(1, MAX_LIMIT))
            .unwrap_or(DEFAULT_LIMIT);
        let filter_ids = params["filterIds"].as_str().unwrap_or("").trim().to_string();
        let cooled_ids = parse_id_set(params.get("cooledIds"));
        let avoid_ids = parse_id_set(params.get("avoidIds"));

        let requested_session = params["session"].as_str().unwrap_or("").trim().to_string();
        let (session_id, entry) = if requested_session.is_empty() {
            let state = create_session(content, cookie, typ, playlist).await?;
            let sid = Uuid::new_v4().to_string();
            let entry = SessionEntry {
                inner: Arc::new(tokio::sync::Mutex::new(FeedSession {
                    typ: typ.to_string(),
                    playlist: playlist.to_string(),
                    state,
                })),
                at: Instant::now(),
            };
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            Self::prune(&mut map);
            map.insert(sid.clone(), entry.clone());
            (sid, entry)
        } else {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            Self::prune(&mut map);
            let found = map.get_mut(&requested_session).map(|e| {
                e.at = Instant::now();
                e.clone()
            });
            match found {
                Some(e) => (requested_session, e),
                None => return Err("刷剧会话已过期".into()),
            }
        };

        let mut session = entry.inner.lock().await;
        if session.typ != typ || session.playlist != playlist {
            return Err("刷剧会话参数不一致".into());
        }
        if !avoid_ids.is_empty() {
            let avoid_slot = match &mut session.state {
                FeedState::Boards(s) => Some(&mut s.avoid_ids),
                _ => None,
            };
            if let Some(avoid) = avoid_slot {
                for id in avoid_ids {
                    avoid.insert(id);
                }
                if avoid.len() > 80 {
                    let keep: Vec<String> = avoid.iter().take(80).cloned().collect();
                    avoid.clear();
                    avoid.extend(keep);
                }
            }
        }

        let response = match &mut session.state {
            FeedState::Recommend(s) => {
                recommend_page(
                    content,
                    acct,
                    cookie,
                    s,
                    &filter_ids,
                    &cooled_ids,
                    limit,
                )
                .await?
            }
            FeedState::Boards(s) => {
                boards_page(content, cookie, s, limit).await?
            }
        };

        let mut out = response;
        out["session"] = json!(session_id);
        Ok(out)
    }
}

enum FeedState {
    Recommend(RecommendState),
    Boards(BoardState),
}

struct FeedSession {
    typ: String,
    playlist: String,
    state: FeedState,
}

fn normalize_type(raw: &str) -> &'static str {
    match raw.trim() {
        "comic_series_rank" | "comic" => "comic_series_rank",
        "human" => "human",
        "ai_playlet" | "ai" => "ai_playlet",
        _ => "all",
    }
}

fn normalize_playlist(raw: &str) -> &'static str {
    match raw.trim() {
        "hot" => "hot",
        "new" => "new",
        _ => "recommend",
    }
}

struct BoardSeed {
    id: String,
    weight: f64,
}

async fn create_session(
    content: &Arc<Content>,
    cookie: &str,
    typ: &str,
    playlist: &str,
) -> Result<FeedState, String> {
    if playlist == "recommend" {
        if let Some((channel, board)) = recommend_source(typ) {
            return Ok(FeedState::Recommend(RecommendState::new(
                typ, channel, board,
            )));
        }
    }

    let wants = board_seeds(typ, playlist);
    if wants.is_empty() {
        return Err("当前播放单暂无可用来源".into());
    }
    let options = content.category_options(cookie, typ).await?;
    let available: HashSet<String> = options.boards.into_iter().map(|b| b.id).collect();
    let seeds: Vec<BoardSeed> = wants
        .into_iter()
        .filter(|s| available.contains(&s.id))
        .collect();
    if seeds.is_empty() {
        return Err("当前类型暂无可用榜单".into());
    }
    let source = if playlist == "recommend" { "board" } else { "boards" };
    Ok(FeedState::Boards(BoardState::new(typ, source, seeds)))
}

fn recommend_source(typ: &str) -> Option<(&'static str, &'static str)> {
    match typ {
        "all" => Some(("16", "ranklist_hot_sc")),
        "comic_series_rank" => Some(("36", "comic_series_hot_rank")),
        "human" => Some(("39", "human_hot_sc")),
        _ => None,
    }
}

fn board_seeds(typ: &str, playlist: &str) -> Vec<BoardSeed> {
    let one = |id: &str| vec![BoardSeed {
        id: id.to_string(),
        weight: 1.0,
    }];
    match playlist {
        "new" => match typ {
            "all" => vec![
                BoardSeed {
                    id: "ranklist_new_rank_sc".into(),
                    weight: 4.0,
                },
                BoardSeed {
                    id: "ranklist_chase_update".into(),
                    weight: 1.0,
                },
            ],
            "comic_series_rank" => one("comic_series_new_rank"),
            "human" => one("human_new_rank"),
            "ai_playlet" => one("ai_playlet_new_rank"),
            _ => Vec::new(),
        },
        "hot" => {
            let ids: &[&str] = match typ {
                "all" => &HOT_ALL,
                "comic_series_rank" => &HOT_COMIC,
                "human" => &HOT_HUMAN,
                "ai_playlet" => &HOT_AI,
                _ => &[],
            };
            ids.iter()
                .map(|id| BoardSeed {
                    id: (*id).to_string(),
                    weight: 1.0,
                })
                .collect()
        }
        _ => {
            if typ == "ai_playlet" {
                vec![BoardSeed {
                    id: "ai_playlet_hot_sc".into(),
                    weight: 1.0,
                }]
            } else {
                Vec::new()
            }
        }
    }
}

fn parse_id_set(value: Option<&Value>) -> HashSet<String> {
    let mut out = HashSet::new();
    match value {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let s = s.trim();
                    if !s.is_empty() {
                        out.insert(s.to_string());
                    }
                }
            }
        }
        Some(Value::String(s)) => {
            for part in s.split(',') {
                let p = part.trim();
                if !p.is_empty() {
                    out.insert(p.to_string());
                }
            }
        }
        _ => {}
    }
    out
}

// ------------------------------------------------------------------------------------------------
// Single channel foryou recommendation with same-type recommendation board fallback and cooldown pool.
// ------------------------------------------------------------------------------------------------

struct RecommendState {
    type_id: String,
    channel: String,
    board_id: String,
    offset: i32,
    cell: String,
    upstream_session: String,
    board_offset: i32,
    board_session: String,
    on_board: bool,
    dry_pages: i32,
    seen_ids: HashSet<String>,
    fallback_ids: HashSet<String>,
    fallback: VecDeque<Series>,
    pending: VecDeque<Series>,
    exhausted: bool,
}

impl RecommendState {
    fn new(type_id: &str, channel: &str, board_id: &str) -> Self {
        Self {
            type_id: type_id.to_string(),
            channel: channel.to_string(),
            board_id: board_id.to_string(),
            offset: 0,
            cell: String::new(),
            upstream_session: String::new(),
            board_offset: 0,
            board_session: String::new(),
            on_board: false,
            dry_pages: 0,
            seen_ids: HashSet::new(),
            fallback_ids: HashSet::new(),
            fallback: VecDeque::new(),
            pending: VecDeque::new(),
            exhausted: false,
        }
    }

    fn enter_board(&mut self) {
        self.on_board = true;
        self.offset = 0;
        self.cell.clear();
        self.upstream_session.clear();
        self.board_offset = 0;
        self.board_session.clear();
        self.dry_pages = 0;
    }

    fn classify(&mut self, items: Vec<Series>, cooled: &HashSet<String>) -> usize {
        let mut added = 0usize;
        for item in items {
            if item.id.is_empty() || item.id == "0" {
                continue;
            }
            if self.seen_ids.contains(&item.id) {
                continue;
            }
            if cooled.contains(&item.id) {
                if self.fallback_ids.insert(item.id.clone()) {
                    self.fallback.push_back(item);
                }
                continue;
            }
            self.seen_ids.insert(item.id.clone());
            self.pending.push_back(item);
            added += 1;
        }
        added
    }

    fn drain_fallback(&mut self) -> usize {
        let mut added = 0usize;
        while let Some(item) = self.fallback.pop_front() {
            if self.seen_ids.insert(item.id.clone()) {
                self.pending.push_back(item);
                added += 1;
            }
        }
        added
    }
}

async fn recommend_page(
    content: &Arc<Content>,
    acct: &Arc<Account>,
    cookie: &str,
    st: &mut RecommendState,
    filter_ids: &str,
    cooled: &HashSet<String>,
    limit: usize,
) -> Result<Value, String> {
    let mut last_err: Option<String> = None;
    for _ in 0..12 {
        if !st.pending.is_empty() {
            return Ok(take_page(&mut st.pending, limit, true, false, "for_you"));
        }
        if st.exhausted {
            if st.drain_fallback() > 0 {
                continue;
            }
            if st.seen_ids.is_empty() {
                if let Some(err) = last_err.take() {
                    return Err(err);
                }
            }
            return Ok(take_page(&mut st.pending, limit, false, true, "for_you"));
        }

        if !st.on_board {
            match content
                .for_you(
                    acct,
                    &st.channel,
                    st.offset,
                    &st.cell,
                    &st.upstream_session,
                    filter_ids,
                    None,
                )
                .await
            {
                Ok((page, next_cell, next_session)) => {
                    st.offset = page.next;
                    st.cell = next_cell;
                    st.upstream_session = next_session;
                    let added = st.classify(page.items, cooled);
                    st.dry_pages = if added == 0 { st.dry_pages + 1 } else { 0 };
                    if !page.more || st.dry_pages >= 2 {
                        st.enter_board();
                    }
                }
                Err(err) => {
                    last_err = Some(err);
                    st.enter_board();
                }
            }
        } else {
            match content
                .feed_board_page(
                    cookie,
                    &st.type_id,
                    &st.board_id,
                    st.board_offset,
                    &st.board_session,
                )
                .await
            {
                Ok(page) => {
                    st.board_offset = page.next;
                    st.board_session = page.session;
                    let added = st.classify(page.items, cooled);
                    st.dry_pages = if added == 0 { st.dry_pages + 1 } else { 0 };
                    if !page.more || st.dry_pages >= 2 {
                        st.exhausted = true;
                    }
                }
                Err(err) => {
                    last_err = Some(err);
                    st.exhausted = true;
                }
            }
        }
    }

    if !st.pending.is_empty() {
        return Ok(take_page(
            &mut st.pending,
            limit,
            !st.exhausted,
            false,
            "for_you",
        ));
    }
    if st.exhausted {
        if st.seen_ids.is_empty() && st.fallback.is_empty() {
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        return Ok(take_page(&mut st.pending, limit, false, true, "for_you"));
    }
    Ok(take_page(&mut st.pending, limit, true, false, "for_you"))
}

// ------------------------------------------------------------------------------------------------
// Board playlists (hot / new / ai recommend): multi-board weighted shuffle bag, round loop.
// ------------------------------------------------------------------------------------------------

struct BoardCursor {
    id: String,
    weight: f64,
    offset: i32,
    session: String,
    more: bool,
}

struct BoardState {
    type_id: String,
    source: String,
    boards: Vec<BoardCursor>,
    bag: VecDeque<Series>,
    round_seen_ids: HashSet<String>,
    avoid_ids: HashSet<String>,
    round: u64,
    empty_fill_streak: u32,
}

impl BoardState {
    fn new(type_id: &str, source: &str, seeds: Vec<BoardSeed>) -> Self {
        Self {
            type_id: type_id.to_string(),
            source: source.to_string(),
            boards: seeds
                .into_iter()
                .map(|s| BoardCursor {
                    id: s.id,
                    weight: s.weight.max(0.01),
                    offset: 0,
                    session: String::new(),
                    more: true,
                })
                .collect(),
            bag: VecDeque::new(),
            round_seen_ids: HashSet::new(),
            avoid_ids: HashSet::new(),
            round: 1,
            empty_fill_streak: 0,
        }
    }

    fn reset_round(&mut self) {
        self.round += 1;
        self.round_seen_ids.clear();
        for board in &mut self.boards {
            board.offset = 0;
            board.session.clear();
            board.more = true;
        }
    }
}

struct BoardPageResult {
    idx: usize,
    result: Result<Page, String>,
}

async fn fill_boards_once(
    content: &Arc<Content>,
    cookie: &str,
    st: &mut BoardState,
) -> Result<(), String> {
    if st.boards.iter().all(|b| !b.more) {
        st.reset_round();
    }
    let active: Vec<usize> = st
        .boards
        .iter()
        .enumerate()
        .filter(|(_, b)| b.more)
        .map(|(i, _)| i)
        .collect();
    if active.is_empty() {
        return Ok(());
    }
    let futs = active.iter().map(|&idx| {
        let board = &st.boards[idx];
        let id = board.id.clone();
        let offset = board.offset;
        let session = board.session.clone();
        let typ = st.type_id.clone();
        async move {
            let result = content
                .feed_board_page(cookie, &typ, &id, offset, &session)
                .await;
            BoardPageResult { idx, result }
        }
    });
    let results = futures_util::future::join_all(futs).await;

    let mut candidates: Vec<(Series, f64, f64)> = Vec::new();
    let mut rng = rand::thread_rng();
    for item in results {
        let board = &mut st.boards[item.idx];
        match item.result {
            Ok(page) => {
                let old_offset = board.offset;
                let next = page.next;
                board.session = page.session;
                board.offset = next;
                board.more = page.more && next > old_offset;
                for series in page.items {
                    if series.id.is_empty() || series.id == "0" {
                        continue;
                    }
                    if !st.round_seen_ids.insert(series.id.clone()) {
                        continue;
                    }
                    let u: f64 = rand::Rng::gen_range(&mut rng, 1e-12..1.0);
                    let weighted = u.powf(1.0 / board.weight);
                    candidates.push((series, board.weight, weighted));
                }
            }
            Err(_) => {
                // 单个榜单失败只跳过本榜本轮，其他榜仍可用。
                board.more = false;
            }
        }
    }
    if candidates.is_empty() {
        st.empty_fill_streak += 1;
        return Ok(());
    }
    st.empty_fill_streak = 0;
    candidates.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    let avoid = &st.avoid_ids;
    let (mut normal, mut avoided): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|(series, _, _)| !avoid.contains(&series.id));
    normal.append(&mut avoided);
    for (series, _, _) in normal {
        st.bag.push_back(series);
    }
    Ok(())
}

async fn boards_page(
    content: &Arc<Content>,
    cookie: &str,
    st: &mut BoardState,
    limit: usize,
) -> Result<Value, String> {
    for _ in 0..16 {
        if !st.bag.is_empty() {
            break;
        }
        fill_boards_once(content, cookie, st).await?;
        if !st.bag.is_empty() {
            break;
        }
        if st.empty_fill_streak >= 4 {
            return Err("榜单加载失败".into());
        }
    }
    if st.bag.is_empty() {
        return Err("榜单暂无内容".into());
    }
    let round = st.round;
    let mut out = take_page(&mut st.bag, limit, true, false, &st.source);
    out["round"] = json!(round);
    Ok(out)
}

// ------------------------------------------------------------------------------------------------
// Shared helpers
// ------------------------------------------------------------------------------------------------

fn take_page(
    queue: &mut VecDeque<Series>,
    limit: usize,
    more: bool,
    exhausted: bool,
    source: &str,
) -> Value {
    let mut items = Vec::new();
    while items.len() < limit {
        match queue.pop_front() {
            Some(item) => items.push(item),
            None => break,
        }
    }
    json!({
        "items": items,
        "more": more,
        "exhausted": exhausted,
        "source": source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_rules() {
        let all_hot = board_seeds("all", "hot");
        let comic_hot = board_seeds("comic_series_rank", "hot");
        let human_hot = board_seeds("human", "hot");
        let ai_hot = board_seeds("ai_playlet", "hot");
        assert_eq!(all_hot.len(), 5);
        assert_eq!(comic_hot.len(), 2);
        assert_eq!(human_hot.len(), 4);
        assert_eq!(ai_hot.len(), 4);
        assert!(!all_hot.iter().any(|b| b.id == "ranklist_hot_sc"));
        assert!(!comic_hot.iter().any(|b| b.id == "comic_series_hot_rank"));
        assert!(!human_hot.iter().any(|b| b.id == "human_hot_sc"));
        assert!(!ai_hot.iter().any(|b| b.id == "ai_playlet_hot_sc"));
        let all_new = board_seeds("all", "new");
        assert_eq!(all_new.len(), 2);
        assert_eq!(all_new[0].id, "ranklist_new_rank_sc");
        assert_eq!(all_new[1].id, "ranklist_chase_update");
        let ai_rec = board_seeds("ai_playlet", "recommend");
        assert_eq!(ai_rec.len(), 1);
        assert_eq!(ai_rec[0].id, "ai_playlet_hot_sc");
        assert_eq!(recommend_source("all"), Some(("16", "ranklist_hot_sc")));
        assert_eq!(
            recommend_source("comic_series_rank"),
            Some(("36", "comic_series_hot_rank"))
        );
        assert_eq!(
            recommend_source("human"),
            Some(("39", "human_hot_sc"))
        );
        assert_eq!(recommend_source("ai_playlet"), None);
    }

    #[test]
    fn recommend_defers_cooled_items_to_fallback() {
        let mut st = RecommendState::new("all", "16", "ranklist_hot_sc");
        let cooled: HashSet<String> = ["a".to_string()].into_iter().collect();
        let items = vec![
            Series {
                id: "a".into(),
                ..Default::default()
            },
            Series {
                id: "b".into(),
                ..Default::default()
            },
            Series {
                id: "a".into(),
                ..Default::default()
            },
        ];
        assert_eq!(st.classify(items, &cooled), 1);
        assert_eq!(st.pending.len(), 1);
        assert_eq!(st.fallback.len(), 1);
        assert_eq!(st.pending.front().unwrap().id, "b");
        assert_eq!(st.fallback.front().unwrap().id, "a");
        assert_eq!(st.drain_fallback(), 1);
        let ids: Vec<&str> = st.pending.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a"]);
    }
}
