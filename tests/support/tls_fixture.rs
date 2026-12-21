//! Public certificates and key for the loopback TLS test server only.

use anyhow::Result;
use rustls::pki_types::{pem::PemObject as _, CertificateDer, PrivateKeyDer};

pub const CA: &str = "-----BEGIN CERTIFICATE-----
MIIBdjCCARugAwIBAgIBATAKBggqhkjOPQQDAjAhMR8wHQYDVQQDDBZjdHggc2Vz
c2lvbiBmaXh0dXJlIENBMCAXDTIwMDEwMTAwMDAwMFoYDzIxMjYwMTAxMDAwMDAw
WjAhMR8wHQYDVQQDDBZjdHggc2Vzc2lvbiBmaXh0dXJlIENBMFkwEwYHKoZIzj0C
AQYIKoZIzj0DAQcDQgAE9GFwis3fl9Qb/vtkpVgix155pyxjgPhTv2ks06cKJGX8
IC5THVQzm1sg65BoiEE/2Hxiqt1H6eRGCfnHn3aFvqNCMEAwDwYDVR0TAQH/BAUw
AwEB/zAOBgNVHQ8BAf8EBAMCAQYwHQYDVR0OBBYEFP6dfTzpfodUvD78qYXVTVVB
75tCMAoGCCqGSM49BAMCA0kAMEYCIQCA/HgejsWJqD5PXzBihFH4+DFkURfIpPai
snOHlWAS/AIhANumJY4r+EQnDDATR8VK77gxzFwYv4rCraBmDH9yyUNi
-----END CERTIFICATE-----";

pub const CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----
MIIBuTCCAV+gAwIBAgIBAjAKBggqhkjOPQQDAjAhMR8wHQYDVQQDDBZjdHggc2Vz
c2lvbiBmaXh0dXJlIENBMCAXDTIwMDEwMTAwMDAwMFoYDzIxMjYwMTAxMDAwMDAw
WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNC
AAS1dTwXwMp6Nyxl/CcHNORRsR0e6cbdZ+6fM57Vr0uDLWGiTNUuh0WKnFsRWjNJ
8fmEyWxqMEN+T/iWETM2Vqe4o4GSMIGPMAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/
BAQDAgeAMBMGA1UdJQQMMAoGCCsGAQUFBwMBMBoGA1UdEQQTMBGCCWxvY2FsaG9z
dIcEfwAAATAdBgNVHQ4EFgQUUUYZcvQTROKqt3gWCan+i2FOIHYwHwYDVR0jBBgw
FoAU/p19POl+h1S8PvyphdVNVUHvm0IwCgYIKoZIzj0EAwIDSAAwRQIgXCx5vbBd
OhUXS6vz7CjTOnyzz2Yl0avTK87AjGSFRwcCIQC/uXfkT2cfSx7CR6LqqGamIpj1
JKXnYaaqT+12o1uFDw==
-----END CERTIFICATE-----";

const KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg5JVZXpBemljRb1B+
YjF/lXgi9fZB32aIX2xa+JUBDEOhRANCAAS1dTwXwMp6Nyxl/CcHNORRsR0e6cbd
Z+6fM57Vr0uDLWGiTNUuh0WKnFsRWjNJ8fmEyWxqMEN+T/iWETM2Vqe4
-----END PRIVATE KEY-----";

pub fn config() -> Result<rustls::ServerConfig> {
    Ok(rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(CERTIFICATE.as_bytes())?],
            PrivateKeyDer::from_pem_slice(KEY.as_bytes())?,
        )?)
}
