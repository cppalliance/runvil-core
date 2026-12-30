//! Represents a run's 32-byte seed and deterministic values derived from it
//! for replayable Engine runs.
//!
//! Reach for this module when starting or replaying a run (pass a [`RunSeed`]
//! to `RunParams::new`) or when Engine runtime code needs per-section
//! `math.random` seeds via [`LuaRandom`]. For a live run, the caller draws 32
//! bytes from a CSPRNG, records the seed, and passes the recorded seed back
//! verbatim on replay.
//!
//! Every value derived from a [`RunSeed`] passes through an internal SHA-256
//! derivation tagged with a distinct `runvil.<purpose>.v1` domain prefix.
//! That covers both [`LuaRandom`] and
//! [`GuardNonce::from_seed`](crate::untrusted::GuardNonce::from_seed). Each
//! derivation is deterministic and one-way, so exposing one derived value
//! never reveals the seed or any value derived under another tag. The tags
//! and byte order are part of the replay contract and never change silently.
//!
//! Pick a different module for related needs:
//!
//! - Use [`untrusted`](crate::untrusted) for the run's guard nonce and its
//!   envelope helper (note that guard wrapping is currently disabled and
//!   returns external text unchanged).
//! - Use [`ids`](crate::ids) for deterministic chain, task, and section entry
//!   IDs; those come from local counters rather than the seed.
//! - Use your own CSPRNG to generate random bytes before wrapping them with
//!   [`RunSeed::from_bytes`]; this module only hashes a seed you already
//!   supply.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

/// What a run seed's text form must be, for a refusal to name.
const REQUIRED: &str = "a run seed is 64 lowercase hex characters";

/// The 32-byte root seed supplied by the caller to drive a single run's
/// deterministic, seed-derived values.
///
/// One instance seeds every derived value in the run, including its
/// [`LuaRandom`] source for section `math.random` generators and its
/// [`GuardNonce`](crate::untrusted::GuardNonce). For a live run, draw the 32
/// bytes from a CSPRNG and record the seed; for a replay, pass the recorded
/// seed back verbatim.
///
/// [`Display`](fmt::Display) and [`Serialize`] intentionally emit all 64
/// lowercase hex characters so callers can persist and reload the seed.
/// [`Debug`](fmt::Debug) prints `RunSeed(..)` with no bytes, so traces,
/// panics, and assertion failures never expose the seed. Avoid logging the
/// `Display` or serialized text anywhere the seed should remain private.
///
/// Construct a `RunSeed` from raw bytes with [`Self::from_bytes`], or from
/// its 64-character lowercase hex text form through [`Deserialize`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RunSeed([u8; 32]);

impl RunSeed {
    /// Wraps raw `bytes` as a [`RunSeed`] without hashing or validating them.
    ///
    /// Use this when you already have 32 bytes in memory (for example from a
    /// CSPRNG buffer or a fixed test seed). Use [`Deserialize`] instead when
    /// reading the recorded 64-character lowercase hex form.
    ///
    /// This constructor cannot fail. For live runs, drawing cryptographically
    /// random bytes is the caller's responsibility.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> RunSeed {
        RunSeed(bytes)
    }

    /// Borrows the seed's raw 32 bytes.
    ///
    /// Reach for this when you need the underlying byte array (for example,
    /// binary storage or comparison against raw fixtures). Prefer
    /// [`Display`](fmt::Display) or [`Serialize`] for the canonical
    /// 64-character lowercase hex text form.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Formats the seed as 64 lowercase hex characters, matching its [`Serialize`]
/// representation.
///
/// Because this outputs the full seed bytes, use [`Debug`](fmt::Debug)
/// instead when writing diagnostic logs or error messages.
impl fmt::Display for RunSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// Formats the seed as `RunSeed(..)`, omitting all bytes so diagnostics,
/// panics, and test failures never leak it.
impl fmt::Debug for RunSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RunSeed(..)")
    }
}

/// Serializes the seed as a 64-character lowercase hex string matching
/// [`Display`](fmt::Display).
impl Serialize for RunSeed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Deserializes a seed from exactly 64 lowercase hex characters (`'0'..='9'`
/// and `'a'..='f'`).
///
/// Accepts UTF-8 strings or valid UTF-8 byte slices directly from the
/// deserializer without taking ownership first.
///
/// # Errors
/// Fails if the input is not valid UTF-8, contains any character outside
/// lowercase ASCII hex (reporting the first offending character and its byte
/// offset before checking length), or does not have length 64 (reporting the
/// actual character count). Failing leaves no state modified, so retrying
/// with corrected input is safe.
impl<'de> Deserialize<'de> for RunSeed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(crate::text::TextVisitor(|text: &str| {
            parse_hex(text).map(RunSeed)
        }))
    }
}

/// Per-run derived source used to seed each section VM's Lua `math.random`
/// generator deterministically.
///
/// Stock Lua seeds `math.random` from the clock and a memory address, which
/// breaks repeatability across runs with identical inputs. The Engine derives
/// one `LuaRandom` per run via [`Self::from_seed`] and calls
/// [`Self::entry_seed`] with each section entry's ID to pass a deterministic
/// seed pair to `math.randomseed`. Draws then vary from run to run and from
/// entry to entry, while replaying identically for the same seed and entry
/// ID.
///
/// Lua's `math.random` is not cryptographic, so assume a prompt reading
/// enough draws can recover the 128-bit seed given to its section VM. Those
/// bits are the first 16 bytes of a SHA-256 digest of this value and the
/// entry ID, and this value is itself a domain-tagged SHA-256 digest of
/// [`RunSeed`], so recovering a VM seed reveals neither the run seed, nor the
/// guard nonce, nor any other section entry's seed.
///
/// Unlike [`RunSeed`], `LuaRandom` derives [`Debug`](fmt::Debug) and prints
/// its 32 derived bytes directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaRandom([u8; 32]);

impl LuaRandom {
    /// Derives a run's `math.random` seed source from `seed` under the
    /// `runvil.lua-random.v1` domain tag.
    ///
    /// Call this once per run (as the runtime does when initializing run
    /// state), then call [`Self::entry_seed`] for each section entry. The
    /// derivation is deterministic, pure, and one-way.
    #[must_use]
    pub fn from_seed(seed: &RunSeed) -> LuaRandom {
        LuaRandom(derive(LUA_RANDOM_DOMAIN, seed))
    }

    /// Derives the two `i64` seeds passed to Lua's `math.randomseed` for the
    /// section entry named by `entry_id`.
    ///
    /// Computes SHA-256 over this instance's 32 bytes followed by
    /// `entry_id`'s UTF-8 bytes, then interprets the first 16 digest bytes as
    /// two big-endian `i64` values. Passing distinct `entry_id` values is the
    /// caller's responsibility when calling this directly; in an Engine run,
    /// no two section entries share an ID, so no two section VMs share a
    /// seed.
    ///
    /// This derivation is part of the run's replay contract and never changes
    /// silently.
    #[must_use]
    pub fn entry_seed(&self, entry_id: &str) -> [i64; 2] {
        let digest = Sha256::new()
            .chain_update(self.0)
            .chain_update(entry_id)
            .finalize();
        let (words, _) = digest.as_chunks::<8>();
        [words[0], words[1]].map(i64::from_be_bytes)
    }
}

/// SHA-256 over `domain`, then `seed`'s bytes.
///
/// Every value derived from a run's seed comes from here under its own
/// `runvil.<purpose>.v1` tag, so no two purposes share a digest. The
/// derivation is part of the run's replay contract and never changes
/// silently.
#[must_use]
pub(crate) fn derive(domain: &[u8], seed: &RunSeed) -> [u8; 32] {
    let digest = Sha256::new()
        .chain_update(domain)
        .chain_update(seed.0)
        .finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// The domain tag hashed ahead of the seed, so the source of the
/// `math.random` seeds never equals a SHA-256 of the same seed bytes taken
/// for any other purpose.
const LUA_RANDOM_DOMAIN: &[u8] = b"runvil.lua-random.v1";

/// The 32 bytes `text` spells in 64 lowercase hex characters, or a refusal
/// naming the first character outside that form or the actual length.
fn parse_hex(text: &str) -> Result<[u8; 32], String> {
    if let Some((at, found)) = text
        .char_indices()
        .find(|(_, c)| !matches!(c, '0'..='9' | 'a'..='f'))
    {
        return Err(format!("{REQUIRED}, found {found:?} at byte {at}"));
    }
    if text.len() != 64 {
        return Err(format!("{REQUIRED}, found {} characters", text.len()));
    }
    let mut bytes = [0u8; 32];
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = (nibble(*high) << 4) | nibble(*low);
    }
    Ok(bytes)
}

/// The value of one lowercase hex digit `parse_hex` has already checked.
const fn nibble(digit: u8) -> u8 {
    match digit {
        b'0'..=b'9' => digit - b'0',
        _ => digit - b'a' + 10,
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the run seed and the values derived from it: the derivation's
    //! known answer, the nonce it yields, the seed's serde form, and its
    //! redacted `Debug`.

    use std::fmt::Write as _;

    use super::*;
    use crate::test_support::{SEED, Seeded, assert_wire};
    use crate::untrusted::GuardNonce;

    /// `bytes` as lowercase hex.
    fn hex(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut out, byte| {
            write!(out, "{byte:02x}").expect("a String takes every write");
            out
        })
    }

    #[test]
    fn derive_matches_its_known_answer() {
        // SHA-256 over `runvil.guard-nonce.v1` then the bytes 0x00..=0x1f,
        // computed once outside this crate.
        let seed = RunSeed::from_bytes(std::array::from_fn(|i| {
            u8::try_from(i).expect("an index below 32 fits a byte")
        }));
        let expected = "0d89f97db656f4554ed91f0dc4bc9a829d2555c04535cceffdda52e6d44b66cf";
        assert_eq!(hex(&derive(b"runvil.guard-nonce.v1", &seed)), expected);
        assert_eq!(
            GuardNonce::from_seed(&seed).to_string(),
            expected[..32],
            "the nonce is the first half of derive under its own tag"
        );
    }

    #[test]
    fn a_lua_random_entry_seed_matches_its_known_answer() {
        let seed = RunSeed::from_bytes(std::array::from_fn(|i| {
            u8::try_from(i).expect("an index below 32 fits a byte")
        }));
        let random = LuaRandom::from_seed(&seed);
        // Computed outside this crate, with another SHA-256, so a change to
        // the tag, the hashing order, or the byte order fails here.
        assert_eq!(
            random.entry_seed("0.0"),
            [-3_572_835_231_721_551_567, -8_962_037_305_301_457_989]
        );
        assert_eq!(
            random.entry_seed("0.1"),
            [-1_382_469_946_683_854_880, -7_771_455_195_306_047_233]
        );
    }

    #[test]
    fn the_nonce_differs_from_the_seed_and_repeats() {
        let mut rng = Seeded::new(SEED);
        let seed = rng.run_seed();
        let nonce = GuardNonce::from_seed(&seed).to_string();
        let bytes = hex(seed.as_bytes());
        rng.check(
            !bytes.starts_with(&nonce),
            format_args!("the nonce {nonce} is the seed's prefix"),
        );
        rng.check_eq(
            &GuardNonce::from_seed(&seed).to_string(),
            &nonce,
            "one seed, one nonce",
        );
    }

    #[test]
    fn a_run_seed_round_trips_through_serde_as_64_hex_characters() {
        let mut rng = Seeded::new(SEED);
        let seed = rng.run_seed();
        let rendered = hex(seed.as_bytes());
        rng.check_eq(&seed.to_string(), &rendered, "Display is the serde form");
        assert_wire(&seed, &format!("\"{rendered}\""));

        let short = serde_json::from_str::<RunSeed>("\"abc\"")
            .expect_err("three characters are not a seed")
            .to_string();
        assert!(
            short.contains("64 lowercase hex characters") && short.contains("found 3"),
            "the refusal names the required form and the actual length: {short}"
        );
        let upper = serde_json::from_str::<RunSeed>(&format!("\"A{}\"", &rendered[1..]))
            .expect_err("an uppercase digit is not a seed")
            .to_string();
        assert!(
            upper.contains("64 lowercase hex characters") && upper.contains("'A'"),
            "the refusal names the required form and the actual character: {upper}"
        );
    }

    #[test]
    fn seed_inputs_agree_without_owning_the_text() {
        use serde::de::value::{BorrowedBytesDeserializer, BorrowedStrDeserializer, Error};

        let text = "0f".repeat(32);
        let expected = RunSeed::from_bytes([0x0f; 32]);
        let chars = BorrowedStrDeserializer::<Error>::new(&text);
        let bytes = BorrowedBytesDeserializer::<Error>::new(text.as_bytes());
        assert_eq!(RunSeed::deserialize(chars).unwrap(), expected);
        assert_eq!(RunSeed::deserialize(bytes).unwrap(), expected);
        assert!(RunSeed::deserialize(BorrowedBytesDeserializer::<Error>::new(&[0xff])).is_err());
        let invalid = format!("\"{}α\"", "0".repeat(65_536));
        let err = serde_json::from_str::<RunSeed>(&invalid).unwrap_err();
        assert!(err.to_string().contains("at byte 65536"));
    }

    #[test]
    fn a_run_seeds_debug_shows_no_seed_bytes() {
        let seed = RunSeed::from_bytes([0xab; 32]);
        assert_eq!(format!("{seed:?}"), "RunSeed(..)");
        assert_eq!(format!("{seed:#?}"), "RunSeed(..)");
    }
}
