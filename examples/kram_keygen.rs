//! Run offline. The private key never goes to stdout or into Core.
use aws_lc_rs::kem::{DecapsulationKey, ML_KEM_768};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{fs::OpenOptions, io::Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("Provide a new recovery key file path outside the repository")?;
    let key = DecapsulationKey::generate(&ML_KEM_768)?;
    let public = key.encapsulation_key()?.key_bytes()?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(key.key_bytes()?.as_ref())?;
    file.sync_all()?;
    println!("VOX_KRAM_PUBLIC_KEY={}", STANDARD.encode(public.as_ref()));
    Ok(())
}
