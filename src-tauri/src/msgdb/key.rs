use rand::RngCore;

pub(crate) const KEYRING_SERVICE: &str = "cn.yaowutech.snack.msgdb";
const KEY_BYTE_LEN: usize = 32;
pub(crate) const KEY_HEX_LEN: usize = KEY_BYTE_LEN * 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyError {
    /// 系统凭据库明确报告不存在该条目。
    NotFound,
    /// 系统锁屏、权限拒绝或凭据服务暂时不可用；绝不可触发删库或轮换密钥。
    AccessDenied(String),
    /// 其他未知凭据错误；同样不可触发删库。
    Other(String),
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "keyring entry not found"),
            Self::AccessDenied(msg) => write!(f, "keyring access denied: {msg}"),
            Self::Other(msg) => write!(f, "keyring error: {msg}"),
        }
    }
}

pub(crate) trait KeyProvider: Send + Sync {
    fn get_key(&self, account: &str) -> Result<String, KeyError>;
    fn set_key(&self, account: &str, secret_hex: &str) -> Result<(), KeyError>;
    fn delete_key(&self, account: &str) -> Result<(), KeyError>;
}

#[derive(Default)]
pub(crate) struct SystemKeyringProvider;

impl SystemKeyringProvider {
    fn entry(account: &str) -> Result<keyring::Entry, KeyError> {
        keyring::Entry::new(KEYRING_SERVICE, account).map_err(classify_keyring_error)
    }
}

impl KeyProvider for SystemKeyringProvider {
    fn get_key(&self, account: &str) -> Result<String, KeyError> {
        let entry = Self::entry(account)?;
        entry.get_password().map_err(classify_keyring_error)
    }

    fn set_key(&self, account: &str, secret_hex: &str) -> Result<(), KeyError> {
        let entry = Self::entry(account)?;
        entry
            .set_password(secret_hex)
            .map_err(classify_keyring_error)
    }

    fn delete_key(&self, account: &str) -> Result<(), KeyError> {
        let entry = Self::entry(account)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(classify_keyring_error(err)),
        }
    }
}

fn classify_keyring_error(error: keyring::Error) -> KeyError {
    match error {
        keyring::Error::NoEntry => KeyError::NotFound,
        keyring::Error::NoStorageAccess(inner) => KeyError::AccessDenied(inner.to_string()),
        keyring::Error::PlatformFailure(inner) => KeyError::AccessDenied(inner.to_string()),
        keyring::Error::Ambiguous(list) => {
            KeyError::AccessDenied(format!("ambiguous keyring entries ({})", list.len()))
        }
        other => KeyError::Other(other.to_string()),
    }
}

pub(crate) fn generate_hex_key() -> String {
    let mut bytes = [0u8; KEY_BYTE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub(crate) fn validate_hex_key(key: &str) -> bool {
    key.len() == KEY_HEX_LEN && key.bytes().all(|b| b.is_ascii_hexdigit())
}
