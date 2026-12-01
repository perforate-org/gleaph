//! Word-addressed memory the core runs on.
//!
//! The core sees stable memory as a sequence of little-endian `u32` words. The canister supplies
//! an implementation over the raw Stable64 API; tests use [`VecMem`]. An implementation is
//! trusted to keep the contract below, and nothing else is assumed about it.

use vstd::prelude::*;

verus! {

/// Words in one 64 KiB stable-memory page.
pub const PAGE_WORDS: u64 = 16384;

pub trait Mem {
    /// The whole memory, one entry per 32-bit word.
    spec fn words(&self) -> Seq<u32>;

    fn word_len(&self) -> (r: u64)
        ensures
            r == self.words().len(),
    ;

    fn read(&self, w: u64) -> (r: u32)
        requires
            w < self.words().len(),
        ensures
            r == self.words()[w as int],
    ;

    fn write(&mut self, w: u64, v: u32)
        requires
            w < old(self).words().len(),
        ensures
            final(self).words() == old(self).words().update(w as int, v),
    ;

    /// Appends one 64 KiB page ([`PAGE_WORDS`] words), the unit the IC grows stable memory by. New
    /// words hold unspecified values; existing words keep theirs. A refusal (the subnet is out of
    /// memory) changes nothing.
    fn grow_page(&mut self) -> (ok: bool)
        ensures
            ok ==> final(self).words().len() == old(self).words().len() + PAGE_WORDS,
            ok ==> final(self).words().subrange(0, old(self).words().len() as int) == old(self).words(),
            !ok ==> final(self).words() == old(self).words(),
    ;
}

/// Heap memory for tests and benches.
pub struct VecMem {
    pub words: Vec<u32>,
}

impl VecMem {
    pub fn new() -> (r: Self)
        ensures
            r.words@.len() == 0,
    {
        VecMem { words: Vec::new() }
    }
}

impl Mem for VecMem {
    open spec fn words(&self) -> Seq<u32> {
        self.words@
    }

    fn word_len(&self) -> (r: u64) {
        self.words.len() as u64
    }

    fn read(&self, w: u64) -> (r: u32) {
        // Read only by the proof, which the plain build erases.
        #[allow(unused_variables)]
        let words_len = self.words.len();
        proof {
            assert(w < words_len);
        }
        self.words[w as usize]
    }

    fn write(&mut self, w: u64, v: u32) {
        // Read only by the proof, which the plain build erases.
        #[allow(unused_variables)]
        let words_len = self.words.len();
        proof {
            assert(w < words_len);
        }
        self.words.set(w as usize, v);
    }

    fn grow_page(&mut self) -> (ok: bool) {
        let n = PAGE_WORDS;
        if self.words.len() > usize::MAX - n as usize {
            return false;
        }
        let ghost before = self.words@;
        let mut i: u64 = 0;
        while i < n
            invariant
                i <= n,
                self.words@.len() == before.len() + i,
                self.words@.subrange(0, before.len() as int) == before,
                before.len() + n <= usize::MAX,
            decreases n - i,
        {
            self.words.push(0);
            assert(self.words@.subrange(0, before.len() as int) =~= before);
            i += 1;
        }
        true
    }
}

} // verus!

impl Default for VecMem {
    fn default() -> Self {
        Self::new()
    }
}
