//! Cofre de segredos usando DPAPI do Windows (`CryptProtectData`/`CryptUnprotectData`).
//!
//! A chave fica amarrada ao usuÃ¡rio desta mÃ¡quina: sÃ³ este usuÃ¡rio consegue abrir.
//! TambÃ©m fornece codificaÃ§Ã£o hexadecimal (std, sem crate extra) para guardar bytes em JSON.

/// Retorna `true` se o DPAPI estÃ¡ disponÃ­vel (sempre no Windows nesta implementaÃ§Ã£o).
pub fn is_available() -> bool {
    cfg!(windows)
}

/// Cifra bytes com DPAPI. Retorna os bytes cifrados.
pub fn seal(data: &[u8]) -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            CryptProtectData, CRYPT_INTEGER_BLOB,
        };
        use windows_sys::Win32::System::Memory::LocalFree;

        let mut input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // 0x1 = CRYPTPROTECT_UI_FORBIDDEN (sem diÃ¡logo).
        let ok = unsafe {
            CryptProtectData(
                &mut input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0x1,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptProtectData falhou: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut out = vec![0u8; output.cbData as usize];
        unsafe {
            std::ptr::copy_nonoverlapping(output.pbData, out.as_mut_ptr(), output.cbData as usize);
            LocalFree(output.pbData as isize);
        }
        Ok(out)
    }
    #[cfg(not(windows))]
    {
        let _ = data;
        Err("DPAPI disponÃ­vel apenas no Windows".to_string())
    }
}

/// Decifra bytes protegidos por DPAPI.
pub fn open(data: &[u8]) -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            CryptUnprotectData, CRYPT_INTEGER_BLOB,
        };
        use windows_sys::Win32::System::Memory::LocalFree;

        let mut input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &mut input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0x1,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptUnprotectData falhou: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut out = vec![0u8; output.cbData as usize];
        unsafe {
            std::ptr::copy_nonoverlapping(output.pbData, out.as_mut_ptr(), output.cbData as usize);
            LocalFree(output.pbData as isize);
        }
        Ok(out)
    }
    #[cfg(not(windows))]
    {
        let _ = data;
        Err("DPAPI disponÃ­vel apenas no Windows".to_string())
    }
}

/// Cifra bytes e codifica em hexadecimal (para guardar em JSON).
pub fn seal_hex(data: &[u8]) -> Result<String, String> {
    seal(data).map(|b| hex_encode(&b))
}

/// Decodifica hexadecimal e decifra com DPAPI.
pub fn open_hex(s: &str) -> Result<Vec<u8>, String> {
    let bytes = hex_decode(s)?;
    open(&bytes)
}

/// Codifica bytes em hexadecimal minÃºsculo.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decodifica uma string hexadecimal.
pub fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err("hexadecimal com tamanho Ã­mpar".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16).ok_or("dÃ­gito hex invÃ¡lido")?;
        let lo = (bytes[i + 1] as char).to_digit(16).ok_or("dÃ­gito hex invÃ¡lido")?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let data = b"session-string-secreta-123";
        let enc = hex_encode(data);
        assert_eq!(hex_decode(&enc).unwrap(), data);
    }

    #[test]
    fn hex_rejects_odd_and_invalid() {
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_seal_open_round_trip() {
        let data = b"credencial-de-teste-123";
        let sealed = seal(data).expect("DPAPI deveria estar disponÃ­vel no Windows");
        assert_ne!(sealed, data);
        let opened = open(&sealed).expect("deveria decifrar o que foi cifrado");
        assert_eq!(opened, data);
    }
}
