//! Pure part: no I/O, no async runtime; builds for wasm32.

pub mod business;
pub mod callback;
pub mod groups;
pub mod keyboard;
pub mod label;
pub mod media;
pub mod template;
pub mod texts;
pub mod types;

/// `Debug` with the named fields only. The others hold what a person wrote or who they are, and an error or
/// a log line that prints a value must not carry that on.
macro_rules! debug_only {
    ($($ty:ident $(<$life:lifetime>)? { $($field:ident),* })*) => {$(
        impl std::fmt::Debug for $ty $(<$life>)? {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($ty))
                    $(.field(stringify!($field), &self.$field))*
                    .finish_non_exhaustive()
            }
        }
    )*};
}
pub(crate) use debug_only;
