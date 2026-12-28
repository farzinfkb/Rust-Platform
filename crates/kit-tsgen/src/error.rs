//! Why a document has no types.

use std::fmt;

/// Why a document could not be turned into types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// the document is not a JSON object
    NotAnObject,
    /// no `openapi` version string, or one that is not 3.x
    UnsupportedVersion(String),
    /// A JSON Schema document without an object of `$defs`.
    NoDefs,
    /// A `$ref` that points inside a component's schema, such as
    /// `#/components/schemas/User/properties/name`.
    InnerRef(String),
    /// A `$ref` to anything but an existing component of the same document
    /// (`#/components/<section>/<name>`), or to a shared path item (`pathItems`), which is not supported.
    UnknownRef(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotAnObject => f.write_str("the OpenAPI document is not a JSON object"),
            Error::UnsupportedVersion(v) if v.is_empty() => {
                f.write_str("the document has no `openapi` version")
            }
            Error::UnsupportedVersion(v) => {
                write!(f, "unsupported OpenAPI version `{v}` (3.x only)")
            }
            Error::NoDefs => f.write_str("the JSON Schema document has no `$defs`"),
            Error::InnerRef(r) => {
                write!(
                    f,
                    "`{r}` points inside a schema: give that part a name of its own"
                )
            }
            Error::UnknownRef(r) => write!(
                f,
                "`{r}` is no component of this document, or a path item, which cannot be shared"
            ),
        }
    }
}

impl std::error::Error for Error {}
