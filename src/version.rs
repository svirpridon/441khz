//! What this binary is. The image build passes the release tag and commit (CI sets them);
//! a plain `cargo build` reports Cargo.toml's version and "dev".

/// The release: the git tag the image was built from (`KHZ_VERSION` at build time, leading
/// "v" dropped), else Cargo.toml's version. A release needs no Cargo.toml bump.
pub const VERSION: &str = match option_env!("KHZ_VERSION") {
    Some(s) if !s.is_empty() => without_v(s),
    _ => env!("CARGO_PKG_VERSION"),
};

/// The git commit (`KHZ_GIT_SHA` at build time), else "dev".
pub const BUILD: &str = match option_env!("KHZ_GIT_SHA") {
    Some(s) if !s.is_empty() => s,
    _ => "dev",
};

const fn without_v(tag: &str) -> &str {
    match tag.as_bytes() {
        [b'v', _, ..] => tag.split_at(1).1,
        _ => tag,
    }
}

/// `0.2.0 (1a2b3c4)`, for `--version`, the web UI and the health check.
pub fn long() -> &'static str {
    static LONG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LONG.get_or_init(|| format!("{VERSION} ({})", &BUILD[..BUILD.len().min(7)]))
}

#[cfg(test)]
mod tests {
    #[test]
    fn tags_lose_their_v() {
        assert_eq!(super::without_v("v1.2.3"), "1.2.3");
        assert_eq!(super::without_v("1.2.3"), "1.2.3");
        assert_eq!(super::without_v("v"), "v");
    }
}
