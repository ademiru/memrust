//! Otomatik güncelleme: depo her güncellendiğinde CI yeni bir sürüm yayımlar
//! (`build-N` etiketi, `memrust.exe` + `.sha256` + `.sig`). Tepsi süreci bunu arka planda
//! denetler, imzayı ve SHA-256'yı doğrular, exe'yi yerinde değiştirir ve kendini yeniden başlatır.
//!
//! İmza: ECDSA P-256 / SHA-256 (IEEE P1363, 64 bayt). Özel anahtar yalnız CI'da (GitHub secret),
//! açık anahtar aşağıda exe'ye gömülü. Hesap ele geçirilip yalnız sürüm dosyaları değiştirilirse
//! imza tutmaz ve güncelleme kurulmaz.
//!
//! Ağ: Windows'un kendi WinHTTP'si (sistem vekil sunucusu ve TLS); ek kütüphane yok.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ECCKEY_BLOB, BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALG_HANDLE, BCRYPT_ECDSA_PUBLIC_P256_MAGIC,
    BCRYPT_KEY_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptDestroyKey, BCryptHash, BCryptImportKeyPair,
    BCryptVerifySignature,
};

use crate::sys::{self, wide};

const REPO: &str = "ademiru/memrust";
const ASSET: &str = "memrust.exe";
const MAX_DOWNLOAD: usize = 64 << 20;

/// Sürüm imzalama anahtarının açık yarısı (P-256 X ‖ Y).
const PUBLIC_KEY: [u8; 64] = [
    0x69, 0xfc, 0x7d, 0x7e, 0x64, 0x8d, 0x1d, 0xbe, 0x22, 0xbf, 0xb6, 0xaa, 0xc1, 0x53, 0xee, 0x5a, 0x5b, 0xe3, 0xb0,
    0x82, 0xc2, 0x3a, 0x9b, 0xb5, 0x86, 0x39, 0xb8, 0xf1, 0xbe, 0x3a, 0x67, 0xd9, 0x69, 0x91, 0x77, 0x92, 0x6d, 0x5d,
    0xbd, 0x95, 0x46, 0x78, 0x21, 0xc8, 0xf7, 0x76, 0xbe, 0xe7, 0x19, 0xef, 0xb2, 0xa6, 0xa0, 0x93, 0x98, 0xb9, 0x75,
    0x8d, 0x76, 0xd9, 0x79, 0xad, 0x6b, 0x3a,
];

/// CI'nin verdiği yapı numarası. Yerel derlemede 0: geliştirme sürümü kendini ezmez.
pub fn current_build() -> u32 {
    option_env!("MEMRUST_BUILD").and_then(|v| v.parse().ok()).unwrap_or(0)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Release {
    pub build: u32,
    exe_url: String,
    sha_url: String,
    sig_url: String,
}

/// En son yayımlanan sürüm (yoksa `None`).
pub fn latest() -> Result<Option<Release>, String> {
    let body = get(&format!("https://api.github.com/repos/{REPO}/releases/latest"))?;
    let text = String::from_utf8(body).map_err(|_| "Invalid response".to_owned())?;
    Ok(parse_release(&text))
}

fn parse_release(json: &str) -> Option<Release> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let build = value["tag_name"].as_str()?.strip_prefix("build-")?.parse().ok()?;
    let assets = value["assets"].as_array()?;
    let url = |name: &str| {
        assets
            .iter()
            .find(|a| a["name"].as_str() == Some(name))
            .and_then(|a| a["browser_download_url"].as_str())
            .filter(|u| u.starts_with("https://github.com/"))
            .map(str::to_owned)
    };
    Some(Release {
        build,
        exe_url: url(ASSET)?,
        sha_url: url(&format!("{ASSET}.sha256"))?,
        sig_url: url(&format!("{ASSET}.sig"))?,
    })
}

/// İndirir, doğrular ve çalışan exe'nin yerine koyar. Çalışan dosya `.old` olarak kenara
/// alınır (Windows çalışan exe'nin yeniden adlandırılmasına izin verir); bir sonraki açılışta silinir.
pub fn install(release: &Release) -> Result<(), String> {
    let exe = get(&release.exe_url)?;
    let expected = String::from_utf8(get(&release.sha_url)?).map_err(|_| "Invalid checksum".to_owned())?;
    let expected = expected.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    if !exe.starts_with(b"MZ") || exe.len() < 256 * 1024 {
        return Err("Downloaded file is not an executable".to_owned());
    }
    let digest = sha256(&exe)?;
    if hex(&digest) != expected {
        return Err("SHA-256 mismatch".to_owned());
    }
    if !verify_signature(&digest, &get(&release.sig_url)?) {
        return Err("Signature check failed".to_owned());
    }
    replace_exe(&sys::exe_path(), &exe)
}

pub fn replace_exe(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let staged = sibling(path, "new");
    let old = sibling(path, "old");
    std::fs::write(&staged, bytes).map_err(|e| format!("Write failed: {e}"))?;
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(path, &old) {
        let _ = std::fs::remove_file(&staged);
        return Err(format!("Could not move the old version aside: {e}"));
    }
    if let Err(e) = std::fs::rename(&staged, path) {
        let _ = std::fs::rename(&old, path);
        return Err(format!("Could not put the new version in place: {e}"));
    }
    Ok(())
}

/// Önceki güncellemeden kalan `.old` dosyasını siler (hâlâ kilitliyse sonraki açılışa kalır).
pub fn cleanup() {
    let _ = std::fs::remove_file(sibling(&sys::exe_path(), "old"));
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

fn sha256(data: &[u8]) -> Result<[u8; 32], String> {
    let mut digest = [0u8; 32];
    // SAFETY: Tek seferlik SHA-256; giriş ve çıkış tamponları doğru boyutta.
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            std::ptr::null(),
            0,
            data.as_ptr(),
            data.len() as u32,
            digest.as_mut_ptr(),
            32,
        )
    };
    if status != 0 {
        return Err("Hashing failed".to_owned());
    }
    Ok(digest)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 özetinin gömülü açık anahtarla imzalandığını doğrular.
fn verify_signature(digest: &[u8; 32], signature: &[u8]) -> bool {
    if signature.len() != 64 {
        return false;
    }
    let mut blob = Vec::with_capacity(size_of::<BCRYPT_ECCKEY_BLOB>() + PUBLIC_KEY.len());
    blob.extend_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
    blob.extend_from_slice(&32u32.to_le_bytes());
    blob.extend_from_slice(&PUBLIC_KEY);
    let mut key: BCRYPT_KEY_HANDLE = std::ptr::null_mut();
    // SAFETY: Sözde algoritma tutamacı (Windows 10+); blob başlık + X ‖ Y; anahtar aşağıda yok ediliyor.
    unsafe {
        let imported = BCryptImportKeyPair(
            BCRYPT_ECDSA_P256_ALG_HANDLE,
            std::ptr::null_mut(),
            BCRYPT_ECCPUBLIC_BLOB,
            &mut key,
            blob.as_ptr(),
            blob.len() as u32,
            0,
        );
        if imported != 0 {
            return false;
        }
        let status = BCryptVerifySignature(key, std::ptr::null(), digest.as_ptr(), 32, signature.as_ptr(), 64, 0);
        BCryptDestroyKey(key);
        status == 0
    }
}

struct Internet(*mut c_void);

impl Drop for Internet {
    fn drop(&mut self) {
        // SAFETY: WinHTTP tutamacı bir kez kapatılıyor.
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn open(handle: *mut c_void, what: &str) -> Result<Internet, String> {
    if handle.is_null() { Err(format!("{what} failed")) } else { Ok(Internet(handle)) }
}

/// Basit HTTPS GET; yönlendirmeleri WinHTTP izler. Yalnız 200 kabul edilir.
fn get(url: &str) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("https://").ok_or("HTTPS only")?;
    let (host, path) = rest.split_once('/').map_or((rest, "/".to_owned()), |(h, p)| (h, format!("/{p}")));
    let agent = wide(format!("memrust/{} (build {})", env!("CARGO_PKG_VERSION"), current_build()));
    let headers = wide("Accept: application/vnd.github+json, application/octet-stream\r\n");
    // SAFETY: Tüm dizeler çağrılar boyunca yaşıyor; tutamaçlar Internet ile kapatılıyor.
    unsafe {
        let session = open(
            WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, std::ptr::null(), std::ptr::null(), 0),
            "Session",
        )?;
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
        let connection =
            open(WinHttpConnect(session.0, wide(host).as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0), "Connect")?;
        let request = open(
            WinHttpOpenRequest(
                connection.0,
                wide("GET").as_ptr(),
                wide(&path).as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "Request",
        )?;
        if WinHttpSendRequest(request.0, headers.as_ptr(), u32::MAX, std::ptr::null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0
        {
            return Err("Server unreachable".to_owned());
        }
        let mut status = 0u32;
        let mut size = 4u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status as *mut u32).cast(),
            &mut size,
            std::ptr::null_mut(),
        );
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let mut body = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            if WinHttpReadData(request.0, chunk.as_mut_ptr().cast(), chunk.len() as u32, &mut read) == 0 {
                return Err("Download interrupted".to_owned());
            }
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > MAX_DOWNLOAD {
                return Err("File larger than expected".to_owned());
            }
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "tag_name": "build-42",
        "assets": [
            {"name": "memrust.exe.sig", "browser_download_url": "https://github.com/ademiru/memrust/releases/download/build-42/memrust.exe.sig"},
            {"name": "memrust.exe.sha256", "browser_download_url": "https://github.com/ademiru/memrust/releases/download/build-42/memrust.exe.sha256"},
            {"name": "memrust.exe", "browser_download_url": "https://github.com/ademiru/memrust/releases/download/build-42/memrust.exe"}
        ]
    }"#;

    #[test]
    fn parses_release_assets() {
        let release = parse_release(SAMPLE).unwrap();
        assert_eq!(release.build, 42);
        assert!(release.exe_url.ends_with("/memrust.exe"));
        assert!(release.sha_url.ends_with("/memrust.exe.sha256"));
        assert!(release.sig_url.ends_with("/memrust.exe.sig"));
    }

    #[test]
    fn rejects_foreign_tags_hosts_and_missing_assets() {
        assert_eq!(parse_release(&SAMPLE.replace("build-42", "v1.0")), None);
        assert_eq!(parse_release(&SAMPLE.replace("https://github.com/", "https://evil.example/")), None);
        assert_eq!(parse_release(r#"{"tag_name":"build-3","assets":[]}"#), None);
        assert_eq!(parse_release("çöp"), None);
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(hex(&sha256(b"abc").unwrap()), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    /// Gerçek özel anahtarla (CI'daki) imzalanmış örnek: "memrust signing test".
    const TEST_SIGNATURE: [u8; 64] = [
        0x01, 0xab, 0x08, 0x22, 0xbd, 0xce, 0x67, 0x34, 0xcc, 0xc9, 0x17, 0x93, 0xba, 0xff, 0x32, 0xd7, 0x19, 0x50,
        0x1a, 0xd1, 0xd1, 0xd1, 0x0d, 0xd9, 0x50, 0x86, 0x1c, 0x48, 0x5b, 0x29, 0xf0, 0xa6, 0x15, 0x7b, 0xdc, 0x2b,
        0x6b, 0x51, 0x81, 0x41, 0xfb, 0xe1, 0x42, 0x61, 0xfb, 0x9c, 0x25, 0xfc, 0xb8, 0xd0, 0x02, 0x4a, 0x38, 0xbd,
        0xf4, 0x95, 0x08, 0x9b, 0x44, 0x86, 0x2f, 0x4a, 0x7b, 0x75,
    ];

    #[test]
    fn signature_from_release_key_verifies_and_tampering_fails() {
        let digest = sha256(b"memrust signing test").unwrap();
        assert!(verify_signature(&digest, &TEST_SIGNATURE));

        let other = sha256(b"memrust signing test!").unwrap();
        assert!(!verify_signature(&other, &TEST_SIGNATURE), "başka içerik aynı imzayla geçmemeli");

        let mut forged = TEST_SIGNATURE;
        forged[10] ^= 1;
        assert!(!verify_signature(&digest, &forged));
        assert!(!verify_signature(&digest, &TEST_SIGNATURE[..63]));
    }

    #[test]
    fn replace_swaps_files_and_keeps_old_aside() {
        let dir = std::env::temp_dir().join(format!("memrust-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("memrust.exe");
        std::fs::write(&exe, b"eski").unwrap();
        replace_exe(&exe, b"yeni").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"yeni");
        assert_eq!(std::fs::read(dir.join("memrust.exe.old")).unwrap(), b"eski");
        assert!(!dir.join("memrust.exe.new").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
