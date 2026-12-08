//! The drop order: a total order over a layer's features.
//!
//! Any prefix of a total order is a valid keep-set, so "a feature never
//! vanishes as you zoom in" comes free: each zoom keeps a prefix, and a shorter
//! prefix is inside a longer one.
//!
//! Rankers sit behind the [`Ranker`] trait, chosen by flag, with contract tests
//! in `tests/contract.rs` written against the trait.
//!
//! The default, [`Evenstar`]: order each maxzoom tile's features by a lottery
//! weighted to the large ones, then visit the tiles in a fixed pseudo-random
//! order taking each tile's next unranked feature, round after round. Every
//! round takes one feature from every tile that has any left, so no region is
//! emptied — a global sort by area would give a city's small parcels up to one
//! lake. Large features still rise: one spanning `k` tiles gets `k` chances in
//! the first round, a rank of about `(T+1)/(k+1)`. See §8 of the design notes
//! and `docs/rank_sim.py`.

use lyv_core::{PerFeature, TileCoord};

/// How big a feature is: area for polygons, length for lines, nothing for
/// points. The three kinds race separately, so an area is never compared with
/// a length. Zero-area polygons are dropped at read time, so zero area means a
/// line or a point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub area: f64,
    pub length: f64,
}

/// Polygons, lines, points.
const TIERS: usize = 3;

impl Size {
    /// Which race this is in: polygons, lines or points.
    fn tier(self) -> usize {
        if self.area > 0.0 {
            0
        } else if self.length > 0.0 {
            1
        } else {
            2
        }
    }

    /// Weight in its tier's draw: size squared, so a polygon twice the size of
    /// another wins four times in five, not two in three. Points weigh equally.
    fn weight(self) -> f64 {
        let size = if self.area > 0.0 {
            self.area
        } else if self.length > 0.0 {
            self.length
        } else {
            return 1.0;
        };
        size * size
    }

    pub fn polygon(area: f64) -> Self {
        Self { area, length: 0.0 }
    }

    pub fn line(length: f64) -> Self {
        Self { area: 0.0, length }
    }

    pub fn point() -> Self {
        Self {
            area: 0.0,
            length: 0.0,
        }
    }
}

/// Which features are in which tile, and how big each is. Built during the
/// cut; sizes are the whole feature's, not a clipped piece's, so a large
/// polygon doesn't rank low in a tile that caught only its corner.
///
/// Flat lists of `(bucket, feature)` pairs rather than a list per bucket: the
/// ranking grid is deeper than maxzoom, so 30.6M small features fill 41.9M
/// buckets of about three ids each, and a `Vec` per bucket in a tree cost
/// three times what the ids did.
#[derive(Clone, Default, Debug)]
pub struct Layer {
    /// Pairs from [`add`](Self::add), not yet sent to `parts`: a batch's own,
    /// so small.
    entries: Vec<(u64, u64)>,
    /// Every other pair, the bucket as the scramble of its key, split into
    /// [`PARTS`] by the bucket's top bits. The scramble is a bijection, so
    /// sorting the pairs puts the buckets in visiting order without ties, and
    /// [`unscramble`] gives the key back; splitting by top bits keeps that
    /// order across parts, and a bucket never spans two.
    ///
    /// Each part is chunks, allocated once each, until settled, then one
    /// sorted `Vec`. Settling a part copies only that part, so the pairs are
    /// never held twice: one `Vec` for them all doubled as it grew and copied
    /// again to settle (12.7 GB for a 4.2 GB table on layer 51694).
    /// Empty until the first pair arrives, then `PARTS` long.
    parts: Vec<Vec<Vec<(u64, u64)>>>,
    /// Whether every pair is in a part that's sorted and free of repeats.
    settled: bool,
    sizes: PerFeature<Size>,
}

/// How many parts the pairs are split into: one part is all a settle copies
/// at once, about 265 MB of layer 51694's 4.2 GB.
const PARTS: usize = 16;
const PART_SHIFT: u32 = 64 - PARTS.trailing_zeros();

/// A part's chunks grow with it, from `FIRST_CHUNK` pairs to `CHUNK_PAIRS`.
/// The top is 64 MiB, above the size mimalloc keeps for reuse, so most of a
/// big part's chunks go back to the system when freed. Capacity not yet
/// written is never touched, so it isn't resident.
const FIRST_CHUNK: usize = 1 << 12;
const CHUNK_PAIRS: usize = 4 << 20;

impl Layer {
    /// Record that `id` occupies `tile`. Repeats aren't filtered as they
    /// arrive — a feature can leave several pieces in a tile, and filtering
    /// here would be quadratic — but when the pairs are settled.
    pub fn add(&mut self, tile: TileCoord, id: u64, size: Size) {
        self.sizes.insert(id, size);
        self.entries.push((scramble(key_of(&tile)), id));
        self.settled = false;
    }

    /// Counts for the memory report (`lyv::footprint`): buckets, ids, id
    /// capacity, sizes, and the bytes the sizes take. Capacity above ids means
    /// [`shrink`](Self::shrink) was missed.
    pub fn footprint(&self) -> (usize, usize, usize, usize, usize) {
        let chunks = self.parts.iter().flatten();
        (
            self.tiles(),
            self.entries.len() + chunks.clone().map(Vec::len).sum::<usize>(),
            self.entries.capacity() + chunks.map(Vec::capacity).sum::<usize>(),
            self.sizes.len(),
            self.sizes.bytes(),
        )
    }

    /// Once nothing more will be added: sort the pairs, drop repeats, and hand
    /// back the capacity they grew into. It's held until ranking, which can be
    /// the run's peak.
    pub fn shrink(&mut self) {
        self.settle();
        for pairs in self.parts.iter_mut().flatten() {
            pairs.shrink_to_fit();
        }
        self.sizes.shrink();
    }

    fn settle(&mut self) {
        if self.settled {
            return;
        }
        let pending = std::mem::take(&mut self.entries);
        self.spread(&pending);
        drop(pending);
        for part in &mut self.parts {
            if part.len() > 1 {
                let total = part.iter().map(Vec::len).sum();
                let mut joined = Vec::with_capacity(total);
                // Each chunk freed once copied, so the copy overlaps this
                // part by a chunk at most.
                for chunk in part.drain(..) {
                    joined.extend_from_slice(&chunk);
                }
                part.push(joined);
            }
            if let Some(pairs) = part.first_mut() {
                pairs.sort_unstable();
                pairs.dedup();
            }
        }
        self.settled = true;
    }

    /// Send pairs to their parts, starting a chunk wherever the last is full.
    fn spread(&mut self, pairs: &[(u64, u64)]) {
        if pairs.is_empty() {
            return;
        }
        if self.parts.is_empty() {
            self.parts = vec![Vec::new(); PARTS];
        }
        for &pair in pairs {
            let part = &mut self.parts[(pair.0 >> PART_SHIFT) as usize];
            if part
                .last()
                .is_none_or(|chunk| chunk.len() == chunk.capacity())
            {
                let held: usize = part.iter().map(Vec::len).sum();
                part.push(Vec::with_capacity(held.clamp(FIRST_CHUNK, CHUNK_PAIRS)));
            }
            part.last_mut().expect("a chunk was just pushed").push(pair);
        }
        self.settled = false;
    }

    /// Absorb another layer's pairs, for building a layer across threads.
    /// Order doesn't matter: settling sorts them. Copied into this layer's
    /// chunks rather than kept as they come: a batch's own `Vec` grew by
    /// pushing, so can be half empty, and blocks that small are kept by the
    /// allocator after they're freed.
    pub fn merge(&mut self, other: Layer) {
        self.sizes.extend(other.sizes);
        self.spread(&other.entries);
        for chunk in other.parts.into_iter().flatten() {
            self.spread(&chunk);
        }
    }

    pub fn features(&self) -> usize {
        self.sizes.len()
    }

    /// How many buckets hold a feature.
    pub fn tiles(&self) -> usize {
        if self.settled {
            self.parts
                .iter()
                .flatten()
                .map(|pairs| pairs.chunk_by(|a, b| a.0 == b.0).count())
                .sum()
        } else {
            self.entries
                .iter()
                .chain(self.parts.iter().flatten().flatten())
                .map(|(bucket, _)| *bucket)
                .collect::<std::collections::HashSet<_>>()
                .len()
        }
    }

    /// Each part's pairs, settled: in order, each part after the last.
    fn settled_parts(&self) -> impl Iterator<Item = &[(u64, u64)]> {
        debug_assert!(self.settled);
        self.parts
            .iter()
            .map(|part| part.first().map_or(&[][..], Vec::as_slice))
    }

    /// Draw every bucket in place: afterwards each bucket's run of pairs holds
    /// its features in drawn order, and the runs are in visiting order. Returns
    /// where each run starts in its part, with the end of the part's last
    /// appended, part by part as [`settled_parts`](Self::settled_parts) gives
    /// them.
    ///
    /// Ordered by a hash of the coordinate, not a shuffle, so a bucket's
    /// position doesn't depend on which other buckets exist: adding one
    /// doesn't reorder the rest.
    fn draw_buckets(&mut self) -> Vec<Vec<u32>> {
        self.settle();
        let Layer { parts, sizes, .. } = self;
        let mut all = Vec::with_capacity(parts.len());
        let mut ids = Vec::new();
        for part in parts.iter_mut() {
            let Some(pairs) = part.first_mut() else {
                all.push(vec![0]);
                continue;
            };
            // Sized once: pushing doubles, and the copy is held while it moves.
            let mut starts = Vec::with_capacity(pairs.chunk_by(|a, b| a.0 == b.0).count() + 1);
            let mut at = 0;
            for run in pairs.chunk_by_mut(|a, b| a.0 == b.0) {
                starts.push(offset(at));
                at += run.len();
                ids.clear();
                ids.extend(run.iter().map(|(_, id)| *id));
                let drawn = draw(sizes, unscramble(run[0].0), &ids);
                for (slot, id) in run.iter_mut().zip(drawn) {
                    slot.1 = id;
                }
            }
            starts.push(offset(at));
            all.push(starts);
        }
        all
    }

    /// The size as one number. Works because the tiers never overlap.
    fn order_of(&self, id: u64) -> f64 {
        match self.sizes.get(id) {
            Some(size) if size.area > 0.0 => size.area,
            // Lines below every polygon, points below every line.
            Some(size) => -1.0 / (1.0 + size.length),
            None => f64::NEG_INFINITY,
        }
    }
}

/// A position in a part. A part is a sixteenth of the pairs, so this holds
/// for layers far past any yet seen.
fn offset(at: usize) -> u32 {
    u32::try_from(at).expect("a part holds under 4 billion pairs")
}

/// Order one tile's features — sorted, without repeats — by a lottery
/// weighted to the large ones.
///
/// A sort would make the largest feature certain to survive and the
/// smallest certain not to; a neighbourhood of small things sharing a tile
/// with something big would be wiped. The draw gives each a chance in
/// proportion to its weight.
///
/// The exponential race: key `E / w`, `E` from the unit exponential, taken
/// ascending, gives `P(first) = w / Σw` at every place (Efraimidis and
/// Spirakis, 2006). Each tile draws independently, so a feature in ten tiles
/// gets ten chances — which is how evenstar keeps preferring big features.
fn draw(sizes: &PerFeature<Size>, tile: u64, ids: &[u64]) -> Vec<u64> {
    // One queue per kind, interleaved below.
    let mut tiers: [Vec<(f64, u64)>; TIERS] = Default::default();
    for &id in ids {
        let size = sizes.get(id).unwrap_or_else(Size::point);
        let key = exponential(tile, id) / size.weight();
        tiers[size.tier()].push((key, id));
    }
    for tier in tiers.iter_mut() {
        // Reversed so the smallest key, the race's winner, pops first.
        tier.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        tier.reverse();
    }

    let mut out = Vec::with_capacity(tiers.iter().map(Vec::len).sum());
    for step in 0.. {
        let live: Vec<usize> = (0..TIERS).filter(|&i| !tiers[i].is_empty()).collect();
        let Some(&pick) = live.first() else { break };
        // Uniformly among the kinds still holding anything. Mixed-kind
        // layers are rare.
        let pick = if live.len() == 1 {
            pick
        } else {
            live[(scramble(tile ^ scramble(step)) % live.len() as u64) as usize]
        };
        out.push(tiers[pick].pop().expect("picked a non-empty tier").1);
    }
    out
}

/// What a single tile is allowed to be. Zero means no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub bytes: usize,
    pub features: usize,
}

/// The worst tile in a finished level, per limit. They needn't be the same
/// tile; either breaching is enough.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Worst {
    pub bytes: usize,
    pub features: usize,
}

impl Worst {
    /// The worse of two, limit by limit.
    pub fn max(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.max(other.bytes),
            features: self.features.max(other.features),
        }
    }
}

impl Limits {
    /// These limits times `scale`; no limit stays no limit.
    pub fn scaled(&self, scale: f64) -> Self {
        let times = |limit: usize| (limit as f64 * scale).round() as usize;
        Self {
            bytes: times(self.bytes),
            features: times(self.features),
        }
    }

    /// How far past the limits the worst tile is, at least 1: the larger of the
    /// two breaches.
    pub fn overflow(&self, worst: Worst) -> f64 {
        let ratio = |amount: usize, limit: usize| {
            if limit == 0 {
                // Zero means no limit.
                1.0
            } else {
                amount as f64 / limit as f64
            }
        };
        ratio(worst.bytes, self.bytes)
            .max(ratio(worst.features, self.features))
            .max(1.0)
    }
}

/// The longest prefix of the ranking one tile can hold: the cutoff below
/// which its features fit `limits`, or `None` if they all do.
///
/// `features` is each of the tile's features as (rank, bytes), in any order;
/// `fixed` is bytes the tile pays whatever is kept. The level's cutoff is the
/// least of its tiles', which fits every tile at once in a single pass.
/// Dividing the keep-count by the worst tile's overflow, as before, cut too
/// deep when only a few tiles were over (z15 of a 59.9M-feature layer: 4.2x
/// over, cut to 14.4M where 39.7M had fit). Never below the tile's first feature: a blank tile
/// is worse than a heavy one.
pub fn fitting_cutoff(features: &mut [(u32, usize)], fixed: usize, limits: Limits) -> Option<u32> {
    features.sort_unstable();
    let mut bytes = fixed;
    for (count, &(rank, cost)) in features.iter().enumerate() {
        bytes += cost;
        let over = (limits.features != 0 && count + 1 > limits.features)
            || (limits.bytes != 0 && bytes > limits.bytes);
        if over {
            return Some(if count == 0 { rank + 1 } else { rank });
        }
    }
    None
}

/// Produces a total order over a layer's features.
pub trait Ranker {
    /// For flags, messages and test failures.
    fn name(&self) -> &'static str;

    /// Rank every feature, `0` most important: dense, each feature exactly once,
    /// ranks `0..n`. Takes the layer, since drawing reorders it in place.
    fn rank(&self, layer: Layer) -> PerFeature<u32>;
}

/// One feature from every tile, then one more from every tile, and so on. The
/// default.
///
/// "Even" because no tile is skipped; "star" because within a tile it's a
/// weighted lottery, so large features usually win but not always.
#[derive(Debug)]
pub struct Evenstar;

impl Ranker for Evenstar {
    fn name(&self) -> &'static str {
        "evenstar"
    }

    fn rank(&self, mut layer: Layer) -> PerFeature<u32> {
        let starts = layer.draw_buckets();
        let tiles = starts.iter().map(|part| part.len() - 1).sum();
        // How far into its run each tile has got. Features already ranked from
        // another tile are skipped, so every round takes one new feature per
        // tile. A run is a few ids, so its offset fits in 32 bits.
        let mut cursor = vec![0u32; tiles];
        // Ranked in tile order, not id order: see `same_span`.
        let mut ranks = layer.sizes.same_span();
        let mut next = 0u32;

        let mut emitted = true;
        while emitted {
            emitted = false;
            let mut index = 0;
            for (pairs, starts) in layer.settled_parts().zip(&starts) {
                for bounds in starts.windows(2) {
                    let run = &pairs[bounds[0] as usize..bounds[1] as usize];
                    let mut at = cursor[index] as usize;
                    while at < run.len() && ranks.contains(run[at].1) {
                        at += 1;
                    }
                    if at < run.len() {
                        ranks.insert(run[at].1, next);
                        next += 1;
                        emitted = true;
                    }
                    cursor[index] = at as u32;
                    index += 1;
                }
            }
        }
        ranks
    }
}

/// Every feature sorted by size, ignoring position: what evenstar argues
/// against, kept so the comparison can be made on real data.
#[derive(Debug)]
pub struct ByArea;

impl Ranker for ByArea {
    fn name(&self) -> &'static str {
        "by-area"
    }

    fn rank(&self, layer: Layer) -> PerFeature<u32> {
        let mut ids: Vec<u64> = layer.sizes.ids().collect();
        ids.sort_by(|a, b| {
            layer
                .order_of(*b)
                .total_cmp(&layer.order_of(*a))
                .then(scramble(*b).cmp(&scramble(*a)))
        });
        let mut ranks = layer.sizes.same_span();
        for (rank, id) in ids.into_iter().enumerate() {
            ranks.insert(id, rank as u32);
        }
        ranks
    }
}

/// Choose a ranker by name, for the CLI.
pub fn by_name(name: &str) -> Option<Box<dyn Ranker>> {
    match name {
        "evenstar" => Some(Box::new(Evenstar)),
        "by-area" => Some(Box::new(ByArea)),
        _ => None,
    }
}

/// The names `by_name` accepts, in the order a help message should list them.
pub const NAMES: &[&str] = &["evenstar", "by-area"];

/// A tile coordinate as one number, so it can be hashed.
fn key_of(coord: &TileCoord) -> u64 {
    // Includes zoom, so the key is a property of the address.
    (u64::from(coord.z) << 58) | (u64::from(coord.x) << 29) | u64::from(coord.y)
}

/// A draw from the unit exponential, `-ln(U)`, seeded by tile and feature: each
/// tile draws independently, and runs agree.
fn exponential(tile: u64, id: u64) -> f64 {
    // The whole 53-bit mantissa; `+ 1` keeps it off zero.
    let bits = scramble(tile ^ scramble(id)) >> 11;
    let uniform = (bits + 1) as f64 / 9_007_199_254_740_993.0;
    -uniform.ln()
}

/// The inverse of [`scramble`], which is a bijection: each step undone, last
/// first. The multipliers are the inverses of `scramble`'s, mod 2^64.
fn unscramble(value: u64) -> u64 {
    let mut z = value ^ (value >> 31) ^ (value >> 62);
    z = z.wrapping_mul(0x3196_42B2_D24D_8EC3);
    z = z ^ (z >> 27) ^ (z >> 54);
    z = z.wrapping_mul(0x96DE_1B17_3F11_9089);
    z = z ^ (z >> 30) ^ (z >> 60);
    z.wrapping_sub(0x9E37_79B9_7F4A_7C15)
}

/// SplitMix64's finalizer. Not a hashmap hasher, because its output decides
/// what survives and must be the same across runs, machines and versions.
fn scramble(value: u64) -> u64 {
    let mut z = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scramble_is_a_fixed_function_not_a_random_one() {
        // It decides which features survive, so changing it changes every
        // tileset.
        assert_eq!(scramble(0), 16_294_208_416_658_607_535);
        assert_eq!(scramble(1), 10_451_216_379_200_822_465);
    }

    #[test]
    fn unscrambling_gives_back_what_was_scrambled() {
        for value in [
            0,
            1,
            42,
            u64::MAX,
            key_of(&TileCoord {
                z: 17,
                x: 70_000,
                y: 81_234,
            }),
        ] {
            assert_eq!(unscramble(scramble(value)), value);
        }
    }

    #[test]
    fn tile_keys_do_not_collide_across_the_grid() {
        let a = key_of(&TileCoord { z: 14, x: 1, y: 0 });
        let b = key_of(&TileCoord { z: 14, x: 0, y: 1 });
        let c = key_of(&TileCoord {
            z: 14,
            x: 0,
            y: 16_383,
        });
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
    }

    #[test]
    fn a_tile_keeps_the_longest_prefix_that_fits() {
        let limits = Limits {
            bytes: 100,
            features: 3,
        };
        // Four features against three: the fourth by rank goes.
        let mut four = [(40, 1), (10, 1), (30, 1), (20, 1)];
        assert_eq!(fitting_cutoff(&mut four, 0, limits), Some(40));
        // Bytes bind first: 50 fixed, then 30 + 30 is over at rank 20.
        let mut heavy = [(20, 30), (10, 30)];
        assert_eq!(fitting_cutoff(&mut heavy, 50, limits), Some(20));
        // Everything fits.
        let mut light = [(5, 10), (6, 10)];
        assert_eq!(fitting_cutoff(&mut light, 0, limits), None);
        // One feature over on its own is still kept.
        let mut huge = [(7, 500), (9, 1)];
        assert_eq!(fitting_cutoff(&mut huge, 0, limits), Some(8));
    }

    #[test]
    fn a_size_tier_never_overlaps_the_one_above_it() {
        let layer = {
            let mut layer = Layer::default();
            let tile = TileCoord { z: 0, x: 0, y: 0 };
            layer.add(tile, 1, Size::polygon(f64::MIN_POSITIVE));
            layer.add(tile, 2, Size::line(f64::MAX));
            layer.add(tile, 3, Size::point());
            layer
        };
        assert!(layer.order_of(1) > layer.order_of(2));
        assert!(layer.order_of(2) > layer.order_of(3));
    }
}
