//! TOTP (RFC 6238) — второй фактор веб-входа.
//!
//! Код считается из общего секрета и текущего времени: `HMAC-SHA1(secret, T)`
//! с динамическим обрезанием (RFC 4226) до 6 цифр. Сервер секрет не выводит
//! повторно, приложение-аутентификатор хранит его у себя — поэтому перехваченный
//! пароль без телефона не даёт входа, а «код на 30 секунд» нельзя подсмотреть
//! в базе.
//!
//! Криптография — из `ring`, не своя: SHA-1 берётся у того же провайдера, что у
//! TLS-листенера, а HMAC — `ring::hmac` (отдельный крейт `hmac` не нужен).
//! Здесь только TOTP-обвязка: base32-секрет, счётчик шагов, окно и проверка.
//! Векторы RFC 2202 и RFC 6238 — в тестах ниже.

use ring::hmac::{sign, Key, HMAC_SHA1_FOR_LEGACY_USE_ONLY};

fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let key = Key::new(HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    let mut tag = [0u8; 20];
    tag.copy_from_slice(sign(&key, message).as_ref());
    tag
}

/// Шаг времени TOTP, секунды (RFC 6238: 30).
pub const STEP_SECONDS: u64 = 30;
/// Цифр в коде, которые вводит человек.
pub const DIGITS: u32 = 6;
/// Длина секрета: 160 бит, как требует RFC 4226 §4 (R1).
pub const SECRET_BYTES: usize = 20;
/// Окно проверки в шагах: принимаем предыдущий и следующий шаг, чтобы
/// расхождение часов на секунду не запирало владельца.
pub const WINDOW_STEPS: u64 = 1;

/// Буквы base32 (RFC 4648): без 0/1/8/9 — так секрет можно продиктовать.
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// Закодировать секрет в base32 без паддинга: именно эту строку показывает
/// UI и принимает приложение-аутентификатор.
pub fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32_ALPHABET[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32_ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

/// Разобрать base32 (регистр и пробелы не важны, паддинг `=` допускается в
/// хвосте). `None` — строка не является канонической base32: секрет из неё не
/// собираем. Хвостовые биты обязаны быть нулевыми — иначе две разные строки
/// дают один и тот же секрет.
pub fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut padding = false;
    for ch in text.chars() {
        if ch.is_whitespace() || ch == '-' {
            continue;
        }
        if ch == '=' {
            padding = true;
            continue;
        }
        // Паддинг только в хвосте: `MZ=XW` — не base32.
        if padding {
            return None;
        }
        let value = match ch.to_ascii_uppercase() {
            c @ 'A'..='Z' => c as u32 - 'A' as u32,
            c @ '2'..='7' => c as u32 - '2' as u32 + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    if bits > 0 && (buffer & ((1u32 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

/// HOTP (RFC 4226): `HMAC-SHA1(secret, counter)` и динамическое обрезание.
pub fn hotp(secret: &[u8], counter: u64, digits: u32) -> String {
    // 10^10 не влезает в u32: без этого guard «усиление» до 10+ цифр паниковало
    // бы в debug и молча считало неверные коды в release.
    assert!((1..=9).contains(&digits), "digits must be 1..=9");
    let tag = hmac_sha1(secret, &counter.to_be_bytes());
    // RFC 4226 §5.3: берём последние 4 байта, снимаем знаковый бит и режем по
    // модулю 10^digits.
    let offset = (tag[tag.len() - 1] & 0x0f) as usize;
    let binary = (u32::from(tag[offset]) & 0x7f) << 24
        | u32::from(tag[offset + 1]) << 16
        | u32::from(tag[offset + 2]) << 8
        | u32::from(tag[offset + 3]);
    let modulus = 10u32.pow(digits);
    let code = binary % modulus;
    format!("{code:0width$}", width = digits as usize)
}

/// Код для конкретного времени (Unix-секунды).
pub fn totp_at(secret: &[u8], unix_seconds: u64, digits: u32) -> String {
    hotp(secret, unix_seconds / STEP_SECONDS, digits)
}

/// Проверить код в окне ±1 шаг.
///
/// Сравнение — по уже вычисленным строкам: горячий цикл не зависит от того,
/// сколько цифр набрал человек, и не даёт разного времени ответа на «почти
/// верный» код.
pub fn verify(secret: &[u8], code: &str, unix_seconds: u64, digits: u32) -> bool {
    let digits_in = code.chars().filter(|ch| ch.is_ascii_digit()).count();
    if digits_in != digits as usize {
        return false;
    }
    let step = unix_seconds / STEP_SECONDS;
    let expected = code.as_bytes();
    let mut accepted = false;
    // Текущий шаг, затем предыдущий и следующий: окно ±1 шаг. Все три
    // сравнения выполняются всегда и побайтово без раннего выхода: `==` на
    // строках вышел бы на первом несовпадении (ревью bc86dc8, пункт 7).
    for candidate_step in [step, step.saturating_sub(1), step + 1] {
        let candidate = hotp(secret, candidate_step, digits);
        accepted |= constant_time_eq(candidate.as_bytes(), expected);
    }
    accepted
}

/// Побайтовое сравнение без раннего выхода: длина в usize, байты читаются с
/// нулевым заполнением (то же правило, что у `webauth::constant_time_eq`).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_diff = a.len() ^ b.len();
    let mut diff = 0u8;
    for index in 0..a.len().max(b.len()) {
        let x = a.get(index).copied().unwrap_or(0);
        let y = b.get(index).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    len_diff == 0 && diff == 0
}

/// Случайный секрет: 20 байт из двух UUID v4 (16 + 4). В первом UUID шесть
/// бит фиксированы версией, остаётся 154 бита — это выше требования RFC 4226
/// R1 (≥128 бит). UUID берёт случайность из OS RNG, отдельный `rand` не нужен.
pub fn random_secret() -> Vec<u8> {
    let first = uuid::Uuid::new_v4();
    let second = uuid::Uuid::new_v4();
    let mut secret = Vec::with_capacity(SECRET_BYTES);
    secret.extend_from_slice(first.as_bytes());
    secret.extend_from_slice(&second.as_bytes()[..SECRET_BYTES - 16]);
    secret
}

/// `otpauth://`-URI для QR и ручного ввода в приложении.
pub fn otpauth_uri(secret_base32: &str, account: &str, issuer: &str) -> String {
    // Остались только пробелы: &, ?, #, % и не-ASCII в логине ломали URI или
    // подменяли параметры (ревью bc86dc8, заметки).
    let encode = |text: &str| -> String {
        let mut out = String::new();
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':') {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    };
    let label = encode(&format!("{}:{}", issuer, account));
    format!(
        "otpauth://totp/{}?secret={}&issuer={}&algorithm=SHA1&digits={}&period={}",
        label,
        secret_base32,
        encode(issuer),
        DIGITS,
        STEP_SECONDS
    )
}

/// Резервный код: 10 символов hex из UUID (40 бит случайности) — вводится
/// руками, поэтому без регистра и дефисов.
pub fn backup_code() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_ascii_uppercase()
}

/// Нормализация введённого кода: регистр и дефисы/пробелы не важны.
pub fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_uppercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 2202 §3: векторы HMAC-SHA1 — проверяют нашу обвязку и ключ длиннее
    /// блока (он сначала хешируется).
    #[test]
    fn hmac_matches_rfc2202_vectors() {
        let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
        let case = |key: &[u8], message: &[u8], expected: &str| {
            assert_eq!(hex(&hmac_sha1(key, message)), expected);
        };
        case(
            &[0x0b; 20],
            b"Hi There",
            "b617318655057264e28bc0b6fb378c8ef146be00",
        );
        case(
            b"Jefe",
            b"what do ya want for nothing?",
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79",
        );
        case(
            &[0xaa; 20],
            &[0xdd; 50],
            "125d7342b9ac11cd91a39af48aa17b4f63f175d3",
        );
        // Ключ длиннее блока: SHA1(ключ), затем обычный HMAC.
        case(
            &[0xaa; 80],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
            "aa4ae5e15272d00e95705637ce8a3b55ed402112",
        );
    }

    /// RFC 4648 §10: векторы base32.
    #[test]
    fn base32_matches_rfc_vectors() {
        assert_eq!(base32_encode(b""), "");
        assert_eq!(base32_encode(b"f"), "MY");
        assert_eq!(base32_encode(b"fo"), "MZXQ");
        assert_eq!(base32_encode(b"foo"), "MZXW6");
        assert_eq!(base32_encode(b"foob"), "MZXW6YQ");
        assert_eq!(base32_encode(b"fooba"), "MZXW6YTB");
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32_decode("MZXW6YTBOI").unwrap(), b"foobar".to_vec());
        assert_eq!(base32_decode("mzxw6ytboi").unwrap(), b"foobar".to_vec());
        assert_eq!(base32_decode("MZXW6YTBOI====").unwrap(), b"foobar".to_vec());
        assert_eq!(base32_decode("MZ-XW 6YT BOI").unwrap(), b"foobar".to_vec());
        assert!(
            base32_decode("MZXW6!").is_none(),
            "1/0/8/9 и знаки — не base32"
        );
        assert!(base32_decode("MZXW8").is_none(), "8 не входит в алфавит");
        assert!(
            base32_decode("MZXW6YTBOJ").is_none(),
            "ненулевые хвостовые биты — не каноническая запись"
        );
        assert!(
            base32_decode("MZ=XW6YTBOI").is_none(),
            "паддинг только в хвосте"
        );
        assert_eq!(
            base32_decode("MZXW6YTBOI ====").unwrap(),
            b"foobar".to_vec()
        );
    }

    /// RFC 6238 Appendix B: секрет — ASCII «12345678901234567890», SHA1.
    #[test]
    fn totp_matches_rfc6238_vectors() {
        let secret = b"12345678901234567890";
        for (unix, expected) in [
            (59u64, "94287082"),
            (1_111_111_109u64, "07081804"),
            (1_111_111_111u64, "14050471"),
            (1_234_567_890u64, "89005924"),
            (2_000_000_000u64, "69279037"),
            (20_000_000_000u64, "65353130"),
        ] {
            assert_eq!(totp_at(secret, unix, 8), expected, "RFC 6238 при T={unix}");
        }
        // 6 цифр — это те же байты, только по модулю 10^6: последние 6 цифр
        // восьмизначного кода. Так и работает штатный вход.
        assert_eq!(totp_at(secret, 59, 6), "287082");
    }

    #[test]
    fn verify_accepts_previous_and_next_step_only() {
        let secret = b"12345678901234567890";
        let now = 1_111_111_111u64; // шаг 37 037 037
        let current = totp_at(secret, now, 6);
        assert!(verify(secret, &current, now, 6));
        assert!(
            verify(secret, &current, now + STEP_SECONDS, 6),
            "следующий шаг (часы приложения убежали)"
        );
        assert!(
            verify(secret, &current, now - STEP_SECONDS, 6),
            "предыдущий шаг (часы отстают)"
        );
        assert!(
            !verify(secret, &current, now + 2 * STEP_SECONDS, 6),
            "два шага — уже не окно"
        );
        assert!(!verify(secret, "000000", now, 6), "чужой код");
        assert!(!verify(secret, "12345", now, 6), "пять цифр — не код");
        assert!(!verify(secret, "", now, 6), "пустой код");
    }

    #[test]
    fn otpauth_uri_is_well_formed() {
        let uri = otpauth_uri("JBSWY3DPEHPK3PXP", "admin", "slskrd");
        assert!(uri.starts_with("otpauth://totp/slskrd:admin?secret=JBSWY3DPEHPK3PXP"));
        assert!(uri.contains("algorithm=SHA1"));
        assert!(uri.contains("digits=6"));
        assert!(uri.contains("period=30"));
    }

    #[test]
    fn random_secrets_and_backup_codes_have_the_expected_shape() {
        let secret = random_secret();
        assert_eq!(secret.len(), SECRET_BYTES);
        assert_eq!(base32_decode(&base32_encode(&secret)).unwrap(), secret);
        let code = backup_code();
        assert_eq!(code.len(), 10);
        assert!(code.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(normalize_code(" ab-cd ef12 "), "ABCDEF12");
    }
}
