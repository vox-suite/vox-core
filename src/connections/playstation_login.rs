use base64::{Engine, engine::general_purpose::STANDARD};
use vox_connections::providers::{ProviderError, playstation::Client};

// The application identity used by the original October browser flow.
const APP_REDIRECT: &str = "com.scee.psxandroid.scecompcall://redirect";
const APP_AUTH: &str =
    "Basic MDk1MTUxNTktNzIzNy00MzcwLTliNDAtMzgwNmU2N2MwODkxOnVjUGprYTV0bnRCMktxc1A=";

pub fn browser_client() -> Result<Client, ProviderError> {
    let token = APP_AUTH
        .strip_prefix("Basic ")
        .ok_or(ProviderError::Configuration)?;
    let decoded = STANDARD
        .decode(token)
        .map_err(|_| ProviderError::Configuration)?;
    let decoded = std::str::from_utf8(&decoded).map_err(|_| ProviderError::Configuration)?;
    let (client, secret) = decoded
        .split_once(':')
        .ok_or(ProviderError::Configuration)?;
    Client::new(client, secret, APP_REDIRECT)
}

#[cfg(test)]
mod tests {
    #[test]
    fn october_browser_client_needs_no_deployment_configuration() {
        super::browser_client().unwrap();
    }
}
