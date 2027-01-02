use crate::settings::SecretStore;
use std::{io, ptr, slice};
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredFree, CredReadW, CredWriteW,
};

pub struct WindowsCredentialStore;

impl WindowsCredentialStore {
    pub fn write(&self, name: &str, secret: &str) -> io::Result<()> {
        let mut target = target_name(name)?;
        let mut blob: Vec<u16> = secret.encode_utf16().collect();
        let size = blob.len() * size_of::<u16>();
        if size > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The key is too long for Windows Credential Manager.",
            ));
        }
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: size as u32,
            CredentialBlob: blob.as_mut_ptr().cast(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: windows_sys::w!("WindowsAxon").cast_mut(),
            ..Default::default()
        };
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn delete(&self, name: &str) -> io::Result<()> {
        let target = target_name(name)?;
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn target_name(name: &str) -> io::Result<Vec<u16>> {
    if name.is_empty() || name.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid credential name.",
        ));
    }
    Ok(name.encode_utf16().chain([0]).collect())
}

impl SecretStore for WindowsCredentialStore {
    fn read(&self, name: &str) -> io::Result<String> {
        let target = target_name(name)?;
        let mut raw = ptr::null_mut();
        // CredReadW returns an allocation that remains valid until CredFree.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let credential = Credential(raw);
        // Credential Manager owns this UTF-16 blob for the life of the allocation.
        let blob = unsafe { &*credential.0 };
        if blob.CredentialBlobSize == 0 {
            return Ok(String::new());
        }
        let bytes =
            unsafe { slice::from_raw_parts(blob.CredentialBlob, blob.CredentialBlobSize as usize) };
        if bytes.len() % 2 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid credential encoding.",
            ));
        }
        let (pairs, _) = bytes.as_chunks::<2>();
        let utf16: Vec<u16> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        String::from_utf16(&utf16)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

struct Credential(*mut CREDENTIALW);

impl Drop for Credential {
    fn drop(&mut self) {
        unsafe { CredFree(self.0.cast()) };
    }
}
