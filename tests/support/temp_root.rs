//! Run before `main`, while the process has one thread. A bhai `bash` sets `TMPDIR` to
//! the session's scratch, which the guards protect and the project's repository holds,
//! and these tests and the binaries they start build their trees under the temp dir
//! expecting neither. `src/tools/mod.rs` does the same for the unit tests.

#[used]
#[allow(unsafe_code)]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
static TEST_TEMP_ROOT: extern "C" fn() = {
    extern "C" fn outside_any_project() {
        let dir = std::env::temp_dir();
        if bhai::permissions::rules::is_protected(&dir, None)
            || dir.ancestors().any(|d| d.join(".git").exists())
        {
            // SAFETY: no other thread exists yet to read the environment.
            unsafe { std::env::set_var("TMPDIR", "/tmp") }
        }
    }
    outside_any_project
};
