//! Offline 15x15 Freestyle Black-first-win solver, compact winning strategy
//! book, and independent full-board mathematical verifier.
//!
//! Completely isolated from the main NNUE alpha-beta engine (`fast_engine`) and
//! classical engine (`search`), reusing only `FastBoard`, `movegen`, and
//! `Mix9svqEvaluator` (for Black OR-node policy guidance during offline proving).

pub mod dfpn;
pub mod symmetry;
pub mod vct;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::constants::BOARD_AREA;
use crate::fast_engine::board::FastBoard;
use crate::fast_engine::movegen::find_p4_pos;
use crate::fast_engine::pattern::{Pattern4, FE_BLACK, FE_WHITE};
use crate::freestyle_solver::symmetry::{
    canonical_key_from_board, inverse_transform_pos, transform_pos, FastBuildHasher, FastHashMap,
    SymHashTracker, CENTER_POS,
};
use crate::freestyle_solver::vct::{VctConfig, VctSolver};
use crate::rules::RuleSet;

const BOOK_MAGIC: &[u8; 8] = b"RGFWBOOK";
const BOOK_VERSION_V1: u32 = 1;
const BOOK_VERSION_V2: u32 = 2;

#[inline]
pub fn fold_key128_to_64(k: u128) -> u64 {
    (k as u64) ^ ((k >> 64) as u64)
}

/// Resolve the default Freestyle Black-win book path from an explicit path,
/// `RUST_GOMOKU_FREESTYLE_BOOK`, or standard relative locations.
pub fn resolve_default_freestyle_book_path(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(raw) = explicit.filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(env_val) = std::env::var("RUST_GOMOKU_FREESTYLE_BOOK") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let rel_candidates = [
        "freestyle_black_win.book",
        "data/freestyle_black_win.book",
        "opponent/freestyle-book/freestyle_black_win.book",
    ];
    for rel in &rel_candidates {
        let p = PathBuf::from(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for rel in &rel_candidates {
                let p = dir.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Compact winning strategy book mapping canonical Black-to-move position keys
/// to a canonical winning Black move (`0..225`).
///
/// Supports two binary formats:
/// - **v1** (17 bytes/entry, `u128` key LE + `u8` move): used during offline proving/merging.
/// - **v2** (~7.1 bytes/entry, sorted `u64` delta-LEB128 + `u8` move): compact runtime format
///   with verified zero hash collisions and ~10.5 MB in-memory sorted-vector footprint.
#[derive(Clone, Debug, Default)]
pub struct WinningBook {
    pub vct_max_depth: u16,
    entries: FastHashMap<u128, u8>,
    compact_keys: Vec<u64>,
    compact_moves: Vec<u8>,
}

impl WinningBook {
    pub fn new(vct_max_depth: u16) -> Self {
        Self {
            vct_max_depth,
            entries: FastHashMap::default(),
            compact_keys: Vec::new(),
            compact_moves: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        if !self.compact_keys.is_empty() {
            self.compact_keys.len()
        } else {
            self.entries.len()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_compact_v2(&self) -> bool {
        !self.compact_keys.is_empty()
    }

    /// Return `true` when the book contains an empty-board opening move AND
    /// legal Black move-3 replies for every single White move-2 response (`224/224`).
    pub fn is_usable_from_empty_board(&self) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut fb = FastBoard::new(
            RuleSet::Freestyle,
            crate::fast_engine::board::CandRange::Square3Line4,
        );
        let mut sym = SymHashTracker::from_board(&fb);
        let Some(m1) = self.lookup_board(&fb) else {
            return false;
        };
        if m1 >= BOARD_AREA || !fb.is_empty(m1) {
            return false;
        }
        fb.play(m1);
        sym.play(FE_BLACK, m1);

        let mut all_ok = true;
        for w2 in 0..BOARD_AREA {
            if w2 == m1 {
                continue;
            }
            fb.play(w2);
            sym.play(FE_WHITE, w2);
            let (ckey, csym) = sym.canonical();
            let hit = matches!(
                self.lookup_oriented(ckey, csym),
                Some(m3) if m3 < BOARD_AREA && fb.is_empty(m3)
            );
            sym.undo(FE_WHITE, w2);
            fb.undo();
            if !hit {
                all_ok = false;
                break;
            }
        }
        all_ok
    }

    /// Insert a Black move for a board given its `(canonical_key, sym)`.
    pub fn insert_oriented(&mut self, canon_key: u128, sym: usize, actual_move: usize) {
        debug_assert!(actual_move < BOARD_AREA);
        let canon_mv = transform_pos(actual_move, sym) as u8;
        self.insert_canonical(canon_key, canon_mv);
    }

    /// Insert an already-canonical `(key, move)` pair.
    pub fn insert_canonical(&mut self, canon_key: u128, canon_move: u8) {
        debug_assert!((canon_move as usize) < BOARD_AREA);
        if self.is_compact_v2() {
            let k64 = fold_key128_to_64(canon_key);
            match self.compact_keys.binary_search(&k64) {
                Ok(idx) => {
                    self.compact_moves[idx] = canon_move;
                }
                Err(idx) => {
                    self.compact_keys.insert(idx, k64);
                    self.compact_moves.insert(idx, canon_move);
                }
            }
        } else {
            self.entries.insert(canon_key, canon_move);
        }
    }

    /// Lookup a winning Black move given `(canonical_key, sym)`, returning the
    /// move mapped back into the caller's board orientation.
    #[inline]
    pub fn lookup_oriented(&self, canon_key: u128, sym: usize) -> Option<usize> {
        let canon_mv = if !self.compact_keys.is_empty() {
            let k64 = fold_key128_to_64(canon_key);
            let idx = self.compact_keys.binary_search(&k64).ok()?;
            self.compact_moves[idx]
        } else {
            *self.entries.get(&canon_key)?
        };
        Some(inverse_transform_pos(canon_mv as usize, sym))
    }

    /// Lookup directly from a `FastBoard`.
    pub fn lookup_board(&self, board: &FastBoard) -> Option<usize> {
        let (key, sym) = canonical_key_from_board(board);
        self.lookup_oriented(key, sym)
    }

    /// Insert the empty-board opening move (`H8` center) so a merged full-board
    /// book can be queried and verified directly from an empty 15x15 board.
    pub fn insert_empty_board_center(&mut self) {
        let empty = FastBoard::new(
            RuleSet::Freestyle,
            crate::fast_engine::board::CandRange::Square3Line4,
        );
        let (key, sym) = canonical_key_from_board(&empty);
        self.insert_oriented(key, sym, CENTER_POS);
    }

    /// O(1) lookup for immediate tactical wins (`AFive`, unobstructed `BFlex4`)
    /// and symmetry-folded `WinningBook` hits without running VCT.
    pub fn lookup_immediate_or_book_move(&self, board: &FastBoard) -> Option<usize> {
        debug_assert_eq!(board.rule(), RuleSet::Freestyle);
        debug_assert_eq!(board.side_to_move(), FE_BLACK);

        if board.p4_count(FE_BLACK, Pattern4::AFive) > 0 {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
            if pos < BOARD_AREA && board.is_empty(pos) {
                return Some(pos);
            }
        }
        if board.p4_count(FE_WHITE, Pattern4::AFive) == 0
            && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0
        {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::BFlex4) as usize;
            if pos < BOARD_AREA && board.is_empty(pos) {
                return Some(pos);
            }
        }
        if let Some(mv) = self.lookup_board(board) {
            if mv < BOARD_AREA && board.is_empty(mv) {
                return Some(mv);
            }
        }
        None
    }

    /// Runtime move selector for the 100% Black-win Freestyle mode with optional
    /// VCT node budget (`0` = unlimited) and optional wall-clock deadline,
    /// returning `(chosen_move, vct_nodes_visited)`.
    pub fn choose_winning_move_with_budget_nodes(
        &self,
        board: &mut FastBoard,
        vct: &mut VctSolver,
        vct_node_limit: u64,
        deadline: Option<std::time::Instant>,
    ) -> (Option<usize>, u64) {
        if let Some(mv) = self.lookup_immediate_or_book_move(board) {
            return (Some(mv), 0);
        }
        if vct_node_limit == 1 || deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return (None, 0);
        }
        let cfg = VctConfig {
            max_threats: self.vct_max_depth as u8,
            max_attack_moves: 18,
            node_limit: vct_node_limit,
        };
        vct.set_deadline(deadline);
        let outcome = vct.solve_vct(board, cfg, false);
        vct.set_deadline(None);
        (outcome.winning_move, outcome.nodes)
    }

    /// Runtime move selector for the 100% Black-win Freestyle mode with optional
    /// VCT node budget (`0` = unlimited) and optional wall-clock deadline.
    pub fn choose_winning_move_with_budget(
        &self,
        board: &mut FastBoard,
        vct: &mut VctSolver,
        vct_node_limit: u64,
        deadline: Option<std::time::Instant>,
    ) -> Option<usize> {
        self.choose_winning_move_with_budget_nodes(board, vct, vct_node_limit, deadline)
            .0
    }

    /// Runtime move selector for the 100% Black-win Freestyle mode:
    /// 1. Immediate five-in-a-row (`AFive`),
    /// 2. Immediate open-four (`BFlex4`, when White has no `AFive`),
    /// 3. O(1) symmetry-folded `WinningBook` lookup,
    /// 4. Deterministic real-time Freestyle VCT solver (matching the Verifier).
    pub fn choose_winning_move(
        &self,
        board: &mut FastBoard,
        vct: &mut VctSolver,
        vct_node_limit: u64,
    ) -> Option<usize> {
        self.choose_winning_move_with_budget(board, vct, vct_node_limit, None)
    }

    fn sorted_compact_pairs(&self) -> io::Result<Vec<(u64, u8)>> {
        if self.is_compact_v2() {
            Ok(self
                .compact_keys
                .iter()
                .copied()
                .zip(self.compact_moves.iter().copied())
                .collect())
        } else {
            let mut pairs: Vec<(u64, u8)> = self
                .entries
                .iter()
                .map(|(&k, &v)| (fold_key128_to_64(k), v))
                .collect();
            pairs.sort_unstable_by_key(|&(k, _)| k);
            for win in pairs.windows(2) {
                if win[0].0 == win[1].0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "64-bit key collision detected while converting v1 book to compact v2: {:#x}",
                            win[0].0
                        ),
                    ));
                }
            }
            Ok(pairs)
        }
    }

    /// Merge another book into `self` (preserving existing entries on key overlap).
    ///
    /// If either `self` or `other` uses the compact v2 64-bit representation,
    /// `self` is upgraded in-place to compact v2 after strictly verifying zero
    /// 64-bit key collisions in any v1 book being folded.
    pub fn merge_from(&mut self, other: &WinningBook) -> io::Result<()> {
        if !self.is_compact_v2() && !other.is_compact_v2() {
            self.vct_max_depth = self.vct_max_depth.max(other.vct_max_depth);
            for (&k, &v) in &other.entries {
                self.entries.entry(k).or_insert(v);
            }
            return Ok(());
        }
        let self_pairs = self.sorted_compact_pairs()?;
        let other_pairs = other.sorted_compact_pairs()?;
        let mut merged_keys = Vec::with_capacity(self_pairs.len() + other_pairs.len());
        let mut merged_moves = Vec::with_capacity(self_pairs.len() + other_pairs.len());
        let (mut i, mut j) = (0_usize, 0_usize);
        while i < self_pairs.len() && j < other_pairs.len() {
            let (ak, am) = self_pairs[i];
            let (bk, bm) = other_pairs[j];
            if ak < bk {
                merged_keys.push(ak);
                merged_moves.push(am);
                i += 1;
            } else if bk < ak {
                merged_keys.push(bk);
                merged_moves.push(bm);
                j += 1;
            } else {
                merged_keys.push(ak);
                merged_moves.push(am);
                i += 1;
                j += 1;
            }
        }
        while i < self_pairs.len() {
            merged_keys.push(self_pairs[i].0);
            merged_moves.push(self_pairs[i].1);
            i += 1;
        }
        while j < other_pairs.len() {
            merged_keys.push(other_pairs[j].0);
            merged_moves.push(other_pairs[j].1);
            j += 1;
        }
        self.vct_max_depth = self.vct_max_depth.max(other.vct_max_depth);
        self.entries.clear();
        self.compact_keys = merged_keys;
        self.compact_moves = merged_moves;
        Ok(())
    }

    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        if self.is_compact_v2() {
            return self.save_compact_v2(path);
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let mut w = BufWriter::new(file);
        w.write_all(BOOK_MAGIC)?;
        w.write_all(&BOOK_VERSION_V1.to_le_bytes())?;
        w.write_all(&self.vct_max_depth.to_le_bytes())?;
        w.write_all(&0_u16.to_le_bytes())?;

        let mut sorted: Vec<(u128, u8)> = self.entries.iter().map(|(&k, &v)| (k, v)).collect();
        sorted.sort_unstable_by_key(|&(k, _)| k);

        w.write_all(&(sorted.len() as u64).to_le_bytes())?;
        for (k, v) in sorted {
            w.write_all(&k.to_le_bytes())?;
            w.write_all(&[v])?;
        }
        w.flush()
    }

    /// Export a compact v2 binary book (~7.1 bytes/entry on disk, ~9 bytes/entry in RAM).
    ///
    /// Folds 128-bit canonical Zobrist keys to 64-bit, strictly verifies **zero collisions**
    /// across all entries, sorts by `u64` key, and writes LEB128-varint key deltas + 1-byte moves.
    pub fn save_compact_v2(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut pairs: Vec<(u64, u8)> = if !self.compact_keys.is_empty() {
            self.compact_keys
                .iter()
                .copied()
                .zip(self.compact_moves.iter().copied())
                .collect()
        } else {
            self.entries
                .iter()
                .map(|(&k, &v)| (fold_key128_to_64(k), v))
                .collect()
        };
        pairs.sort_unstable_by_key(|&(k, _)| k);
        for win in pairs.windows(2) {
            if win[0].0 == win[1].0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "64-bit key collision detected during v2 compression: {:#x}",
                        win[0].0
                    ),
                ));
            }
        }

        let file = File::create(path)?;
        let mut w = BufWriter::new(file);
        w.write_all(BOOK_MAGIC)?;
        w.write_all(&BOOK_VERSION_V2.to_le_bytes())?;
        w.write_all(&self.vct_max_depth.to_le_bytes())?;
        w.write_all(&0_u16.to_le_bytes())?;
        w.write_all(&(pairs.len() as u64).to_le_bytes())?;

        let mut prev: u64 = 0;
        let mut buf = [0_u8; 10];
        for (k, mv) in pairs {
            let mut delta = k - prev;
            prev = k;
            let mut n = 0_usize;
            while delta >= 0x80 {
                buf[n] = (delta as u8) | 0x80;
                delta >>= 7;
                n += 1;
            }
            buf[n] = delta as u8;
            n += 1;
            w.write_all(&buf[..n])?;
            w.write_all(&[mv])?;
        }
        w.flush()
    }

    pub fn load_from_reader<R: Read>(mut r: R) -> io::Result<Self> {
        let mut header = [0_u8; 24];
        r.read_exact(&mut header)?;
        if &header[0..8] != BOOK_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid WinningBook magic",
            ));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let vct_max_depth = u16::from_le_bytes(header[12..14].try_into().unwrap());
        let count = u64::from_le_bytes(header[16..24].try_into().unwrap()) as usize;

        match version {
            BOOK_VERSION_V1 => {
                let mut entries =
                    FastHashMap::with_capacity_and_hasher(count, FastBuildHasher::default());
                let mut rec = [0_u8; 17];
                for _ in 0..count {
                    r.read_exact(&mut rec)?;
                    let k = u128::from_le_bytes(rec[0..16].try_into().unwrap());
                    let mv = rec[16];
                    if (mv as usize) >= BOARD_AREA {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid move byte {mv} in WinningBook"),
                        ));
                    }
                    entries.insert(k, mv);
                }
                Ok(Self {
                    vct_max_depth,
                    entries,
                    compact_keys: Vec::new(),
                    compact_moves: Vec::new(),
                })
            }
            BOOK_VERSION_V2 => {
                let mut data = Vec::new();
                r.read_to_end(&mut data)?;
                let mut compact_keys = Vec::with_capacity(count);
                let mut compact_moves = Vec::with_capacity(count);
                let mut pos = 0_usize;
                let mut cur: u64 = 0;
                for _ in 0..count {
                    let mut delta: u64 = 0;
                    let mut shift = 0_u32;
                    loop {
                        let b = *data.get(pos).ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated v2 WinningBook delta",
                            )
                        })?;
                        pos += 1;
                        delta |= ((b & 0x7F) as u64) << shift;
                        if (b & 0x80) == 0 {
                            break;
                        }
                        shift += 7;
                        if shift >= 64 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "corrupt v2 WinningBook varint",
                            ));
                        }
                    }
                    let mv = *data.get(pos).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated v2 WinningBook move",
                        )
                    })?;
                    pos += 1;
                    if (mv as usize) >= BOARD_AREA {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid move byte {mv} in v2 WinningBook"),
                        ));
                    }
                    cur = cur.wrapping_add(delta);
                    compact_keys.push(cur);
                    compact_moves.push(mv);
                }
                Ok(Self {
                    vct_max_depth,
                    entries: FastHashMap::default(),
                    compact_keys,
                    compact_moves,
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported WinningBook version {version}"),
            )),
        }
    }

    pub fn load_from_bytes(bytes: &[u8]) -> io::Result<Self> {
        Self::load_from_reader(bytes)
    }

    pub fn load_from_file(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        Self::load_from_reader(BufReader::new(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_v2_roundtrip_matches_v1_exactly() {
        let mut b = WinningBook::new(5);
        b.insert_empty_board_center();
        b.insert_canonical(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210, 42);
        b.insert_canonical(0xffff_0000_1111_2222_3333_4444_5555_6666, 200);

        let tmp = std::env::temp_dir().join("rg_v2_roundtrip_test.book");
        b.save_compact_v2(&tmp).expect("save v2");
        let loaded = WinningBook::load_from_file(&tmp).expect("load v2");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(loaded.len(), b.len());
        assert_eq!(loaded.vct_max_depth, 5);
        for (&k, &mv) in &b.entries {
            assert_eq!(loaded.lookup_oriented(k, 0), Some(mv as usize));
        }
    }

    fn book_with_all_move2_replies() -> WinningBook {
        let mut b = WinningBook::new(5);
        b.insert_empty_board_center();
        for w2 in crate::freestyle_solver::symmetry::unique_white_move2_orbits() {
            let mut fb = FastBoard::new(
                RuleSet::Freestyle,
                crate::fast_engine::board::CandRange::Square3Line4,
            );
            fb.play(CENTER_POS);
            fb.play(w2);
            let m3 = (0..BOARD_AREA)
                .find(|&p| fb.is_empty(p))
                .expect("empty cell for move 3");
            let (ckey, csym) = canonical_key_from_board(&fb);
            b.insert_oriented(ckey, csym, m3);
        }
        b
    }

    #[test]
    fn merge_from_preserves_compact_v2_entries_and_saves() {
        let mut b1 = book_with_all_move2_replies();
        let k_extra1 = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
        b1.insert_canonical(k_extra1, 42);
        let expected_len = b1.len();

        let v2_path = std::env::temp_dir().join("rg_v2_merge_input.book");
        let out_path = std::env::temp_dir().join("rg_v2_merge_output.book");
        b1.save_compact_v2(&v2_path).expect("save v2");
        let reloaded_v2 = WinningBook::load_from_file(&v2_path).expect("load v2");
        let _ = std::fs::remove_file(&v2_path);

        // Single-input merge into an empty WinningBook (repro of `freestyle_solve --merge <v2>`).
        let mut merged = WinningBook::new(5);
        merged.merge_from(&reloaded_v2).expect("merge v2");
        assert_eq!(merged.len(), expected_len);
        assert!(merged.is_compact_v2());
        assert!(merged.is_usable_from_empty_board());

        // Merging another book with both overlapping and new keys keeps `merged`'s entry on overlap.
        let mut b2 = WinningBook::new(6);
        b2.insert_canonical(k_extra1, 99);
        let k_extra2 = 0xffff_0000_1111_2222_3333_4444_5555_6666;
        b2.insert_canonical(k_extra2, 200);
        merged.merge_from(&b2).expect("merge v1 overlap into v2");

        assert_eq!(merged.len(), expected_len + 1);
        assert_eq!(merged.vct_max_depth, 6);
        assert_eq!(merged.lookup_oriented(k_extra1, 0), Some(42));
        assert_eq!(merged.lookup_oriented(k_extra2, 0), Some(200));

        // Saving via `save_to_file` must preserve all v2 entries instead of writing a 0-entry v1 header.
        merged.save_to_file(&out_path).expect("save merged");
        let reloaded_merged = WinningBook::load_from_file(&out_path).expect("reload merged");
        let _ = std::fs::remove_file(&out_path);
        assert_eq!(reloaded_merged.len(), expected_len + 1);
        assert!(reloaded_merged.is_usable_from_empty_board());
        assert_eq!(reloaded_merged.lookup_oriented(k_extra1, 0), Some(42));
        assert_eq!(reloaded_merged.lookup_oriented(k_extra2, 0), Some(200));
    }

    #[test]
    fn center_only_or_partial_move2_book_is_not_usable_from_empty_board() {
        let empty_v1 = WinningBook::new(5);
        assert!(!empty_v1.is_usable_from_empty_board());

        let tmp = std::env::temp_dir().join("rg_empty_v2_test.book");
        empty_v1.save_compact_v2(&tmp).expect("save empty v2");
        let empty_v2 = WinningBook::load_from_file(&tmp).expect("load empty v2");
        let _ = std::fs::remove_file(&tmp);
        assert!(empty_v2.is_empty());
        assert!(!empty_v2.is_usable_from_empty_board());

        let mut openingless = WinningBook::new(5);
        openingless.insert_canonical(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210, 42);
        assert!(!openingless.is_usable_from_empty_board());

        // Center-only book missing move-3 responses must be rejected.
        let mut center_only = WinningBook::new(5);
        center_only.insert_empty_board_center();
        assert!(!center_only.is_usable_from_empty_board());

        // Missing even one White move-2 orbit (e.g. A1 = 0) must be rejected.
        let mut partial = WinningBook::new(5);
        partial.insert_empty_board_center();
        for w2 in crate::freestyle_solver::symmetry::unique_white_move2_orbits()
            .into_iter()
            .skip(1)
        {
            let mut fb = FastBoard::new(
                RuleSet::Freestyle,
                crate::fast_engine::board::CandRange::Square3Line4,
            );
            fb.play(CENTER_POS);
            fb.play(w2);
            let m3 = (0..BOARD_AREA).find(|&p| fb.is_empty(p)).unwrap();
            let (ckey, csym) = canonical_key_from_board(&fb);
            partial.insert_oriented(ckey, csym, m3);
        }
        assert!(!partial.is_usable_from_empty_board());

        let complete = book_with_all_move2_replies();
        assert!(complete.is_usable_from_empty_board());
    }

    #[test]
    fn merge_from_rejects_v1_64bit_key_collision_when_mixing_with_v2() {
        let mut v1_colliding = WinningBook::new(5);
        let k_a: u128 = 0x0000_0000_0000_0001_0000_0000_0000_0000;
        let k_b: u128 = 0x0000_0000_0000_0000_0000_0000_0000_0001;
        assert_eq!(fold_key128_to_64(k_a), fold_key128_to_64(k_b));
        v1_colliding.insert_canonical(k_a, 10);
        v1_colliding.insert_canonical(k_b, 20);

        let mut base = WinningBook::new(5);
        base.insert_empty_board_center();
        let tmp = std::env::temp_dir().join("rg_v2_collision_guard.book");
        base.save_compact_v2(&tmp).expect("save v2");
        let mut v2 = WinningBook::load_from_file(&tmp).expect("load v2");
        let _ = std::fs::remove_file(&tmp);

        let err = v2
            .merge_from(&v1_colliding)
            .expect_err("merging colliding v1 keys into v2 must error instead of dropping");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(v2.len(), 1);

        let err_rev = v1_colliding
            .merge_from(&v2)
            .expect_err("merging v2 into colliding v1 must also error without mutating receiver");
        assert_eq!(err_rev.kind(), io::ErrorKind::InvalidData);
        assert_eq!(v1_colliding.len(), 2);
        assert!(!v1_colliding.is_compact_v2());
    }
}
