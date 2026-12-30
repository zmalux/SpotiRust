//! Um único cliente HTTP para o app inteiro: cada cliente extra custaria a sua cópia
//! dos certificados e do pool de conexões.

use std::{sync::OnceLock, time::Duration};

pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(concat!("SpotiRust/", env!("CARGO_PKG_VERSION")))
            // Vale também para redirecionamentos.
            .https_only(!cfg!(test))
            .connect_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .expect("cliente HTTP")
    })
}
