//! `LuaString` — Lua's byte-string (NOT UTF-8). PORT_STRATEGY §3.3.
//!
//! Short strings (len <= 40, matching Lua's `LUAI_MAXSHORTLEN`) store their
//! bytes inline inside `LuaString` so they require zero secondary heap
//! allocation and live in the same cache line as their `GcHeader`. Long
//! strings store a `Box<[u8]>`. Interning lives in `lua-vm`'s
//! `InternedStringMap`.

const MAX_INLINE_SHORT_LEN: usize = 40;

#[derive(Debug, Clone)]
enum StringStorage {
    Short {
        hash: u32,
        len: u8,
        buf: [u8; MAX_INLINE_SHORT_LEN],
    },
    Long {
        hash: u32,
        bytes: Box<[u8]>,
    },
}

/// Lua's immutable byte-string value.
#[derive(Debug, Clone)]
pub struct LuaString {
    storage: StringStorage,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<LuaString>() == 48);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<lua_gc::GcBox<LuaString>>() == 72);

impl LuaString {
    pub fn from_bytes(b: Vec<u8>) -> Self {
        let hash = Self::hash_bytes(&b, 0);
        if b.len() <= MAX_INLINE_SHORT_LEN {
            Self::from_slice_with_hash(&b, hash)
        } else {
            LuaString {
                storage: StringStorage::Long {
                    hash,
                    bytes: b.into_boxed_slice(),
                },
            }
        }
    }

    /// Construct directly from a borrowed slice with a single allocation (zero
    /// secondary allocation for short strings `len <= 40`).
    pub fn from_slice(b: &[u8]) -> Self {
        let hash = Self::hash_bytes(b, 0);
        Self::from_slice_with_hash(b, hash)
    }

    /// Construct directly from a borrowed slice using a precomputed hash so
    /// callers like `intern_str` avoid hashing the bytes a second time.
    #[inline]
    pub fn from_slice_with_hash(b: &[u8], hash: u32) -> Self {
        if b.len() <= MAX_INLINE_SHORT_LEN {
            let mut buf = [0u8; MAX_INLINE_SHORT_LEN];
            buf[..b.len()].copy_from_slice(b);
            LuaString {
                storage: StringStorage::Short {
                    hash,
                    len: b.len() as u8,
                    buf,
                },
            }
        } else {
            LuaString {
                storage: StringStorage::Long {
                    hash,
                    bytes: Box::from(b),
                },
            }
        }
    }

    pub fn placeholder() -> Self {
        Self::from_slice(&[])
    }

    #[inline(always)]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.storage {
            StringStorage::Short { len, buf, .. } => &buf[..*len as usize],
            StringStorage::Long { bytes, .. } => bytes,
        }
    }

    /// Fast inline byte slice access when the caller already knows `self.is_short()`.
    #[inline(always)]
    pub fn as_short_bytes(&self) -> Option<&[u8]> {
        match &self.storage {
            StringStorage::Short { len, buf, .. } => Some(&buf[..*len as usize]),
            StringStorage::Long { .. } => None,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        match &self.storage {
            StringStorage::Short { len, .. } => *len as usize,
            StringStorage::Long { bytes, .. } => bytes.len(),
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub fn is_short(&self) -> bool {
        matches!(self.storage, StringStorage::Short { .. })
    }

    #[inline(always)]
    pub fn is_long(&self) -> bool {
        !self.is_short()
    }

    #[inline(always)]
    pub fn hash(&self) -> u32 {
        match &self.storage {
            StringStorage::Short { hash, .. } | StringStorage::Long { hash, .. } => *hash,
        }
    }

    #[inline]
    pub fn buffer_bytes(&self) -> usize {
        match &self.storage {
            StringStorage::Short { .. } => 0,
            StringStorage::Long { bytes, .. } => bytes.len() + 2 * std::mem::size_of::<usize>(),
        }
    }

    #[inline]
    pub fn hash_bytes(bytes: &[u8], seed: u32) -> u32 {
        const K1: u64 = 0x9e37_79b9_7f4a_7c15;
        const K2: u64 = 0x517c_c1b7_2722_0a95;
        let len = bytes.len();
        let mut h: u64 = ((seed as u64) ^ (len as u64)).wrapping_mul(K1);
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_ne_bytes(chunk.try_into().unwrap());
            h = (h ^ word).wrapping_mul(K2);
        }
        let rem = chunks.remainder();
        if rem.len() >= 4 {
            let word = u32::from_ne_bytes(rem[..4].try_into().unwrap()) as u64;
            h = (h ^ word).wrapping_mul(K2);
            for &b in &rem[4..] {
                h = (h ^ (b as u64)).wrapping_mul(K2);
            }
        } else {
            for &b in rem {
                h = (h ^ (b as u64)).wrapping_mul(K2);
            }
        }
        h ^= h >> 32;
        h = h.wrapping_mul(K1);
        (h >> 32) as u32
    }

    pub fn hash_long(&mut self) -> u32 {
        self.hash()
    }
}

impl PartialEq for LuaString {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}
impl Eq for LuaString {}
