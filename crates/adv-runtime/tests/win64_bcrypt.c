/* Keys and ciphers of Wine's bcrypt.dll, whose Unix side the host answers.
 * Build at both widths. The exit code is 0 or the line that failed. */
#define _WIN32_WINNT 0x0a00
#include <windows.h>
#include <bcrypt.h>

#define STATUS_AUTH_TAG_MISMATCH ((NTSTATUS)0xc000a002)
#undef STATUS_INVALID_SIGNATURE
#define STATUS_INVALID_SIGNATURE ((NTSTATUS)0xc000a000)
#define STATUS_TOO_SMALL ((NTSTATUS)0xc0000023)
#define IS(call, status) do { if ((NTSTATUS)(call) != (NTSTATUS)(status)) return __LINE__; } while (0)
#define OK(call) IS(call, 0)
#define CHECK(condition) do { if (!(condition)) return __LINE__; } while (0)

static void hex(BYTE *out, const char *text)
{
    for (; *text; text += 2) {
        int high = text[0] <= '9' ? text[0] - '0' : text[0] - 'a' + 10;
        int low = text[1] <= '9' ? text[1] - '0' : text[1] - 'a' + 10;
        *out++ = high << 4 | low;
    }
}

/* The P-256 key of RFC 6979, A.2.5, and SHA-256 of its message "sample". */
static int ecdsa(void)
{
    struct { BCRYPT_ECCKEY_BLOB head; BYTE x[32], y[32], d[32]; } private, copy;
    struct { BCRYPT_ECCKEY_BLOB head; BYTE x[32], y[32]; } public;
    BCRYPT_ALG_HANDLE alg;
    BCRYPT_KEY_HANDLE key, twin, reader;
    BYTE hash[32], sig[64];
    ULONG len;

    private.head.dwMagic = BCRYPT_ECDSA_PRIVATE_P256_MAGIC;
    private.head.cbKey = 32;
    hex(private.x, "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6");
    hex(private.y, "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299");
    hex(private.d, "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721");
    hex(hash, "af2bdbe1aa9b6ec1e2ade1d694f41fc71a831d0268e9891562113d8a62add1bf");
    OK(BCryptOpenAlgorithmProvider(&alg, BCRYPT_ECDSA_P256_ALGORITHM, NULL, 0));
    OK(BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPRIVATE_BLOB, &key, (BYTE *)&private,
                           sizeof(private), 0));
    OK(BCryptSignHash(key, NULL, hash, 32, NULL, 0, &len, 0));
    CHECK(len == 64);
    IS(BCryptSignHash(key, NULL, hash, 32, sig, 63, &len, 0), STATUS_TOO_SMALL);
    OK(BCryptSignHash(key, NULL, hash, 32, sig, 64, &len, 0));
    CHECK(len == 64);
    OK(BCryptExportKey(key, NULL, BCRYPT_ECCPUBLIC_BLOB, NULL, 0, &len, 0));
    CHECK(len == sizeof(public));
    OK(BCryptExportKey(key, NULL, BCRYPT_ECCPUBLIC_BLOB, (BYTE *)&public, sizeof(public), &len, 0));
    CHECK(public.head.dwMagic == BCRYPT_ECDSA_PUBLIC_P256_MAGIC && public.head.cbKey == 32);
    CHECK(!memcmp(public.x, private.x, 64));
    OK(BCryptExportKey(key, NULL, BCRYPT_ECCPRIVATE_BLOB, (BYTE *)&copy, sizeof(copy), &len, 0));
    CHECK(len == sizeof(copy) && !memcmp(&copy, &private, sizeof(copy)));

    /* A duplicate outlives its original. */
    OK(BCryptDuplicateKey(key, &twin, NULL, 0, 0));
    OK(BCryptDestroyKey(key));
    OK(BCryptVerifySignature(twin, NULL, hash, 32, sig, 64, 0));
    OK(BCryptDestroyKey(twin));

    OK(BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &reader, (BYTE *)&public,
                           sizeof(public), 0));
    OK(BCryptVerifySignature(reader, NULL, hash, 32, sig, 64, 0));
    sig[40] ^= 1;
    IS(BCryptVerifySignature(reader, NULL, hash, 32, sig, 64, 0), STATUS_INVALID_SIGNATURE);
    sig[40] ^= 1;
    hash[0] ^= 1;
    IS(BCryptVerifySignature(reader, NULL, hash, 32, sig, 64, 0), STATUS_INVALID_SIGNATURE);
    CHECK(BCryptSignHash(reader, NULL, hash, 32, sig, 64, &len, 0));
    CHECK(BCryptExportKey(reader, NULL, BCRYPT_ECCPRIVATE_BLOB, (BYTE *)&copy, sizeof(copy),
                          &len, 0));
    OK(BCryptDestroyKey(reader));
    public.y[31] ^= 1;
    CHECK(BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &reader, (BYTE *)&public,
                              sizeof(public), 0));
    OK(BCryptCloseAlgorithmProvider(alg, 0));
    return 0;
}

static int generated(void)
{
    BCRYPT_ALG_HANDLE alg;
    BCRYPT_KEY_HANDLE key, peer;
    BCRYPT_SECRET_HANDLE a, b;
    BYTE hash[48] = { 1, 2, 3 }, sig[96], first[48], second[48];
    ULONG len;

    OK(BCryptOpenAlgorithmProvider(&alg, BCRYPT_ECDSA_P384_ALGORITHM, NULL, 0));
    OK(BCryptGenerateKeyPair(alg, &key, 384, 0));
    OK(BCryptFinalizeKeyPair(key, 0));
    OK(BCryptSignHash(key, NULL, hash, 48, sig, 96, &len, 0));
    CHECK(len == 96);
    OK(BCryptVerifySignature(key, NULL, hash, 48, sig, 96, 0));
    hash[47] = 1;
    IS(BCryptVerifySignature(key, NULL, hash, 48, sig, 96, 0), STATUS_INVALID_SIGNATURE);
    OK(BCryptDestroyKey(key));
    OK(BCryptCloseAlgorithmProvider(alg, 0));

    OK(BCryptOpenAlgorithmProvider(&alg, BCRYPT_ECDH_P256_ALGORITHM, NULL, 0));
    OK(BCryptGenerateKeyPair(alg, &key, 256, 0));
    OK(BCryptFinalizeKeyPair(key, 0));
    OK(BCryptGenerateKeyPair(alg, &peer, 256, 0));
    OK(BCryptFinalizeKeyPair(peer, 0));
    OK(BCryptSecretAgreement(key, peer, &a, 0));
    OK(BCryptSecretAgreement(peer, key, &b, 0));
    OK(BCryptDestroyKey(key));
    OK(BCryptDestroyKey(peer));
    for (int i = 0; i < 2; i++) {
        const WCHAR *kdf = i ? BCRYPT_KDF_HASH : L"TRUNCATE";
        OK(BCryptDeriveKey(a, kdf, NULL, first, sizeof(first), &len, 0));
        CHECK(len == (i ? 20 : 32));
        OK(BCryptDeriveKey(b, kdf, NULL, second, sizeof(second), &len, 0));
        CHECK(!memcmp(first, second, len));
    }
    OK(BCryptDestroySecret(a));
    OK(BCryptDestroySecret(b));
    OK(BCryptCloseAlgorithmProvider(alg, 0));

    /* Generic ECC key duplicated before finalization keeps its curve. */
    OK(BCryptOpenAlgorithmProvider(&alg, L"ECDSA", NULL, 0));
    OK(BCryptSetProperty(alg, L"ECCCurveName", (BYTE *)L"secP256r1", sizeof(L"secP256r1"), 0));
    OK(BCryptGenerateKeyPair(alg, &key, 0, 0));
    OK(BCryptDuplicateKey(key, &peer, NULL, 0, 0));
    OK(BCryptDestroyKey(key));
    OK(BCryptFinalizeKeyPair(peer, 0));
    OK(BCryptSignHash(peer, NULL, hash, 32, sig, 64, &len, 0));
    CHECK(len == 64);
    OK(BCryptVerifySignature(peer, NULL, hash, 32, sig, 64, 0));
    OK(BCryptDestroyKey(peer));
    OK(BCryptCloseAlgorithmProvider(alg, 0));
    return 0;
}

static int symmetric(BCRYPT_ALG_HANDLE alg, const WCHAR *mode, BCRYPT_KEY_HANDLE *key)
{
    BYTE secret[16];
    hex(secret, "2b7e151628aed2a6abf7158809cf4f3c");
    OK(BCryptSetProperty(alg, BCRYPT_CHAINING_MODE, (BYTE *)mode,
                         (lstrlenW(mode) + 1) * sizeof(WCHAR), 0));
    OK(BCryptGenerateSymmetricKey(alg, key, NULL, 0, secret, 16, 0));
    return 0;
}

/* NIST SP 800-38A, F.2.1. */
static int cbc(BCRYPT_ALG_HANDLE alg)
{
    BCRYPT_KEY_HANDLE key, twin;
    BYTE iv[16], text[32], expected[32], out[48], back[48];
    ULONG len;

    int line = symmetric(alg, BCRYPT_CHAIN_MODE_CBC, &key);
    if (line) return line;
    hex(text, "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
    hex(expected, "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2");
    hex(iv, "000102030405060708090a0b0c0d0e0f");
    OK(BCryptEncrypt(key, text, 32, NULL, iv, 16, out, 48, &len, 0));
    CHECK(len == 32 && !memcmp(out, expected, 32) && !memcmp(iv, expected + 16, 16));

    /* The vector the first call returned continues the chain. */
    hex(iv, "000102030405060708090a0b0c0d0e0f");
    OK(BCryptEncrypt(key, text, 16, NULL, iv, 16, out, 16, &len, 0));
    OK(BCryptEncrypt(key, text + 16, 16, NULL, iv, 16, out + 16, 16, &len, 0));
    CHECK(!memcmp(out, expected, 32));

    OK(BCryptDuplicateKey(key, &twin, NULL, 0, 0));
    OK(BCryptDestroyKey(key));
    hex(iv, "000102030405060708090a0b0c0d0e0f");
    OK(BCryptEncrypt(twin, text, 21, NULL, iv, 16, out, 48, &len, BCRYPT_BLOCK_PADDING));
    CHECK(len == 32 && !memcmp(out, expected, 16));
    hex(iv, "000102030405060708090a0b0c0d0e0f");
    OK(BCryptDecrypt(twin, out, 32, NULL, iv, 16, back, 48, &len, BCRYPT_BLOCK_PADDING));
    CHECK(len == 21 && !memcmp(back, text, 21));

    /* Switching a live CBC key to ECB without an IV must discard CBC state. */
    hex(expected, "3ad77bb40d7a3660a89ecaf32466ef97f5d3d58503b9699de785895a96fdbaaf");
    OK(BCryptEncrypt(twin, text, 16, NULL, NULL, 0, out, 16, &len, 0));
    OK(BCryptSetProperty(twin, BCRYPT_CHAINING_MODE, (BYTE *)BCRYPT_CHAIN_MODE_ECB,
                         sizeof(BCRYPT_CHAIN_MODE_ECB), 0));
    OK(BCryptEncrypt(twin, text, 16, NULL, NULL, 0, out, 16, &len, 0));
    CHECK(len == 16 && !memcmp(out, expected, 16));
    OK(BCryptDestroyKey(twin));
    return 0;
}

static int streams(BCRYPT_ALG_HANDLE alg)
{
    const WCHAR *modes[] = { BCRYPT_CHAIN_MODE_ECB, BCRYPT_CHAIN_MODE_CFB };
    const char *expected[] = { "3ad77bb40d7a3660a89ecaf32466ef97f5d3d58503b9699de785895a96fdbaaf",
                               "3b79424c9c0dd436bace9e0ed4586a4f" };
    BCRYPT_KEY_HANDLE key;
    ULONG len;

    for (int i = 0; i < 2; i++) {
        BYTE iv[16], text[32], cipher[32], out[32];
        ULONG size = i ? 16 : 32;
        int line = symmetric(alg, modes[i], &key);
        if (line) return line;
        hex(text, "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        hex(cipher, expected[i]);
        hex(iv, "000102030405060708090a0b0c0d0e0f");
        OK(BCryptEncrypt(key, text, size, NULL, i ? iv : NULL, i ? 16 : 0, out, 32, &len, 0));
        CHECK(len == size && !memcmp(out, cipher, size));
        hex(iv, "000102030405060708090a0b0c0d0e0f");
        OK(BCryptDecrypt(key, out, size, NULL, i ? iv : NULL, i ? 16 : 0, out, 32, &len, 0));
        CHECK(len == size && !memcmp(out, text, size));
        OK(BCryptDestroyKey(key));
    }
    return 0;
}

static int gcm(BCRYPT_ALG_HANDLE alg)
{
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO info;
    BCRYPT_KEY_HANDLE key;
    BYTE nonce[12] = { 9, 8, 7 }, aad[20] = { 6, 5 }, tag[16], other[16];
    static BYTE text[100000], out[100000], back[100000];
    ULONG len;

    int line = symmetric(alg, BCRYPT_CHAIN_MODE_GCM, &key);
    if (line) return line;
    for (int i = 0; i < sizeof(text); i++) text[i] = i * 7;
    BCRYPT_INIT_AUTH_MODE_INFO(info);
    info.pbNonce = nonce;
    info.cbNonce = 12;
    info.pbAuthData = aad;
    info.cbAuthData = 20;
    info.pbTag = tag;
    info.cbTag = 16;
    OK(BCryptEncrypt(key, text, sizeof(text), &info, NULL, 0, out, sizeof(out), &len, 0));
    CHECK(len == sizeof(text) && memcmp(out, text, 64) && memcmp(out + 99900, text + 99900, 64));
    OK(BCryptDecrypt(key, out, sizeof(out), &info, NULL, 0, back, sizeof(back), &len, 0));
    CHECK(len == sizeof(text) && !memcmp(back, text, sizeof(text)));
    tag[15] ^= 1;
    IS(BCryptDecrypt(key, out, sizeof(out), &info, NULL, 0, back, sizeof(back), &len, 0),
       STATUS_AUTH_TAG_MISMATCH);
    tag[15] ^= 1;
    aad[0] ^= 1;
    IS(BCryptDecrypt(key, out, sizeof(out), &info, NULL, 0, back, sizeof(back), &len, 0),
       STATUS_AUTH_TAG_MISMATCH);
    /* A message of authenticated data alone. */
    OK(BCryptEncrypt(key, NULL, 0, &info, NULL, 0, NULL, 0, &len, 0));
    memcpy(other, tag, 16);
    OK(BCryptEncrypt(key, NULL, 0, &info, NULL, 0, NULL, 0, &len, 0));
    CHECK(!len && !memcmp(other, tag, 16));
    OK(BCryptDestroyKey(key));
    return 0;
}

static int rsa(void)
{
    BCRYPT_PKCS1_PADDING_INFO pkcs1 = { BCRYPT_SHA256_ALGORITHM };
    BCRYPT_PSS_PADDING_INFO pss = { BCRYPT_SHA256_ALGORITHM, 32 };
    BCRYPT_OAEP_PADDING_INFO oaep = { BCRYPT_SHA1_ALGORITHM, (BYTE *)"tag", 3 };
    void *paddings[] = { &pkcs1, &pss };
    ULONG flags[] = { BCRYPT_PAD_PKCS1, BCRYPT_PAD_PSS };
    BCRYPT_ALG_HANDLE alg;
    BCRYPT_KEY_HANDLE key, copy, reader;
    BYTE hash[32] = { 3, 1, 4 }, sig[128], blob[1024], out[128], back[128];
    ULONG len, size;

    OK(BCryptOpenAlgorithmProvider(&alg, BCRYPT_RSA_ALGORITHM, NULL, 0));
    OK(BCryptGenerateKeyPair(alg, &key, 1024, 0));
    CHECK(BCryptSignHash(key, &pkcs1, hash, 32, sig, 128, &len, BCRYPT_PAD_PKCS1));
    OK(BCryptFinalizeKeyPair(key, 0));
    OK(BCryptExportKey(key, NULL, BCRYPT_RSAFULLPRIVATE_BLOB, blob, sizeof(blob), &size, 0));
    OK(BCryptImportKeyPair(alg, NULL, BCRYPT_RSAFULLPRIVATE_BLOB, &copy, blob, size, 0));
    OK(BCryptExportKey(key, NULL, BCRYPT_RSAPUBLIC_BLOB, blob, sizeof(blob), &size, 0));
    CHECK(((BCRYPT_RSAKEY_BLOB *)blob)->BitLength == 1024);
    OK(BCryptImportKeyPair(alg, NULL, BCRYPT_RSAPUBLIC_BLOB, &reader, blob, size, 0));
    OK(BCryptDestroyKey(key));
    for (int i = 0; i < 2; i++) {
        OK(BCryptSignHash(copy, paddings[i], hash, 32, sig, 128, &len, flags[i]));
        CHECK(len == 128);
        OK(BCryptVerifySignature(reader, paddings[i], hash, 32, sig, 128, flags[i]));
        hash[31] ^= 1;
        IS(BCryptVerifySignature(reader, paddings[i], hash, 32, sig, 128, flags[i]),
           STATUS_INVALID_SIGNATURE);
    }
    OK(BCryptEncrypt(reader, hash, 32, &oaep, NULL, 0, out, 128, &len, BCRYPT_PAD_OAEP));
    CHECK(len == 128);
    OK(BCryptDecrypt(copy, out, 128, &oaep, NULL, 0, back, 128, &len, BCRYPT_PAD_OAEP));
    CHECK(len == 32 && !memcmp(back, hash, 32));
    {
        BYTE raw_label[2] = { 0xff, 0x00 };
        BCRYPT_OAEP_PADDING_INFO raw_oaep = { BCRYPT_SHA256_ALGORITHM, raw_label, 2 };
        OK(BCryptEncrypt(reader, hash, 32, &raw_oaep, NULL, 0, out, 128, &len, BCRYPT_PAD_OAEP));
        CHECK(len == 128);
        OK(BCryptDecrypt(copy, out, 128, &raw_oaep, NULL, 0, back, 128, &len, BCRYPT_PAD_OAEP));
        CHECK(len == 32 && !memcmp(back, hash, 32));
    }
    OK(BCryptDestroyKey(copy));
    OK(BCryptDestroyKey(reader));
    OK(BCryptCloseAlgorithmProvider(alg, 0));
    return 0;
}

int WINAPI WinMain(HINSTANCE instance, HINSTANCE previous, char *command, int show)
{
    BCRYPT_ALG_HANDLE aes;
    int line;

    if ((line = ecdsa()) || (line = generated()) || (line = rsa())) return line;
    OK(BCryptOpenAlgorithmProvider(&aes, BCRYPT_AES_ALGORITHM, NULL, 0));
    if ((line = cbc(aes)) || (line = streams(aes)) || (line = gcm(aes))) return line;
    OK(BCryptCloseAlgorithmProvider(aes, 0));
    return 0;
}
