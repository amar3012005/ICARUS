//! Memory that decrypted content lives in: anonymous (never a file), kept out of swap and out
//! of core dumps where the system allows it, and wiped before it is given back.

use memmap2::MmapMut;
use mseg_format::Result;
use zeroize::Zeroize;

/// A growable buffer of anonymous memory. Bytes past the length are zero.
pub(super) struct Secret {
    map: MmapMut,
    len: usize,
}

const MIN_CAPACITY: usize = 64 * 1024;

fn map(capacity: usize) -> Result<MmapMut> {
    let map = MmapMut::map_anon(capacity.max(MIN_CAPACITY))?;
    hide(&map);
    Ok(map)
}

/// Best effort: a system that refuses (a low `ulimit -l`, an old kernel) leaves the pages
/// swappable, which SECURITY.md says.
#[cfg(unix)]
fn hide(map: &[u8]) {
    let at = map.as_ptr().cast::<libc::c_void>().cast_mut();
    // SAFETY: the range is exactly one live mapping; neither call changes its contents.
    unsafe {
        libc::mlock(at, map.len());
        #[cfg(target_os = "linux")]
        libc::madvise(at, map.len(), libc::MADV_DONTDUMP);
    }
}

#[cfg(not(unix))]
fn hide(_map: &[u8]) {}

/// Stop this process writing core dumps, which would hold what it has decrypted.
pub(super) fn no_core_dumps() {
    #[cfg(unix)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: both calls get a pointer to one live `rlimit`.
            unsafe {
                if libc::getrlimit(libc::RLIMIT_CORE, &mut limit) == 0 {
                    limit.rlim_cur = 0;
                    libc::setrlimit(libc::RLIMIT_CORE, &limit);
                }
            }
        });
    }
}

impl Secret {
    pub(super) fn new(len: usize) -> Result<Secret> {
        Ok(Secret {
            map: map(len)?,
            len,
        })
    }

    /// Change the length, keeping what is below it. New bytes are zero.
    pub(super) fn resize(&mut self, len: usize) -> Result<()> {
        if len > self.map.len() {
            let mut grown = map(len.max(self.map.len().saturating_mul(2)))?;
            grown[..self.len].copy_from_slice(&self.map[..self.len]);
            wipe(&mut self.map);
            self.map = grown;
        } else if len < self.len {
            self.map[len..self.len].zeroize();
        }
        self.len = len;
        Ok(())
    }
}

fn wipe(map: &mut [u8]) {
    map.zeroize();
}

impl std::ops::Deref for Secret {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.map[..self.len]
    }
}

impl std::ops::DerefMut for Secret {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.map[..self.len]
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.map);
    }
}
