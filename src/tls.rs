//! Outgoing HTTP client setup: rustls with Mozilla's roots compiled in.
//!
//! reqwest's own default reads the system's CA store and fails to build a
//! client where there is none (slim containers, minimal systems), even if
//! only plain HTTP is spoken.

pub fn client_builder() -> reqwest::ClientBuilder {
    let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .filter_map(|der| reqwest::Certificate::from_der(der).ok());
    reqwest::Client::builder().tls_certs_only(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_root_loads() {
        for der in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
            reqwest::Certificate::from_der(der).unwrap();
        }
        client_builder().build().unwrap();
    }
}
