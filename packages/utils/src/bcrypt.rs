use anyhow::Result;

use bcrypt::{DEFAULT_COST, hash, verify as do_verify};

const BCRYPT_PREFIX: &str = "{bcrypt}";

/// 验证给定明文与存储值是否匹配。
/// 存储值可为原始 bcrypt hash，或以 `{bcrypt}` 前缀包装的形式（历史兼容）。
pub fn verify_password(input_raw: impl ToString, storage: impl ToString) -> Result<bool> {
    let storage = storage.to_string();
    let hash_str = if storage.starts_with(BCRYPT_PREFIX) {
        storage.trim_start_matches(BCRYPT_PREFIX)
    } else {
        storage.as_str()
    };
    Ok(do_verify(input_raw.to_string(), hash_str)?)
}

/// 生成不带前缀的 bcrypt hash（直接用于底层存储或进一步包装）
pub fn generate_hash(password_raw: impl ToString) -> Result<String> {
    Ok(hash(password_raw.to_string(), DEFAULT_COST)?.to_string())
}

/// 生成带 `{bcrypt}` 前缀的存储值，便于在数据库中区分加密方案
pub fn generate_storage_password(password_raw: impl ToString) -> Result<String> {
    let h = generate_hash(password_raw)?;
    Ok(format!("{}{}", BCRYPT_PREFIX, h))
}

/// [`verify_password`] 的异步形态：bcrypt 是同步 CPU 运算（默认 cost 12，
/// 单次约数百毫秒），必须放到 blocking pool，不能占住 Tokio worker。
pub async fn verify_password_async(input_raw: String, storage: String) -> Result<bool> {
    tokio::task::spawn_blocking(move || verify_password(input_raw, storage))
        .await
        .map_err(|e| anyhow::anyhow!("password verification task failed: {e}"))?
}

/// [`generate_storage_password`] 的异步形态（blocking pool，理由同上）。
pub async fn generate_storage_password_async(password_raw: String) -> Result<String> {
    tokio::task::spawn_blocking(move || generate_storage_password(password_raw))
        .await
        .map_err(|e| anyhow::anyhow!("password hashing task failed: {e}"))?
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn generate_password_hash() {
        let map = [("user", "password_raw")];

        for (user, password_raw) in map.iter() {
            log::info!("{}: {}", user, generate_hash(password_raw).unwrap())
        }
    }
}
