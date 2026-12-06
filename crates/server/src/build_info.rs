//! Numéro de build (compteur de commits de `main`, posé par la CI) et révision git.
//! Un build local ou de branche n'a pas de numéro : 0, jamais proposé ni appliqué.

/// Numéro de build de ce binaire (`ENGINEX_BUILD` à la compilation, 0 sinon).
pub const BUILD: u64 = parse(option_env!("ENGINEX_BUILD"));

/// Révision git de ce binaire (`ENGINEX_REVISION` à la compilation, `dev` sinon).
pub const REVISION: &str = match option_env!("ENGINEX_REVISION") {
    Some(r) => r,
    None => "dev",
};

const fn parse(s: Option<&str>) -> u64 {
    let Some(s) = s else { return 0 };
    let b = s.as_bytes();
    if b.is_empty() {
        return 0;
    }
    let mut n: u64 = 0;
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            return 0;
        }
        n = match n.checked_mul(10) {
            Some(v) => match v.checked_add((b[i] - b'0') as u64) {
                Some(v) => v,
                None => return 0,
            },
            None => return 0,
        };
        i += 1;
    }
    n
}

/// Numéro de build de l'image : posé par le lanceur (`ENGINEX_IMAGE_BUILD`) quand le binaire
/// tourne depuis une mise à jour, sinon celui du binaire.
pub fn image_build() -> u64 {
    std::env::var("ENGINEX_IMAGE_BUILD")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(BUILD)
}

/// Vrai quand le lanceur a démarré ce binaire (mise à jour dans le conteneur).
pub fn running_from_update() -> bool {
    std::env::var("ENGINEX_LAUNCHED").is_ok_and(|v| v == "1")
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parse_build_number() {
        assert_eq!(parse(None), 0);
        assert_eq!(parse(Some("")), 0);
        assert_eq!(parse(Some("412")), 412);
        assert_eq!(parse(Some("4x")), 0);
    }
}
