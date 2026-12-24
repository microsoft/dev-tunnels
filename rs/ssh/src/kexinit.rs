// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! SSH_MSG_KEXINIT encoding, parsing and algorithm negotiation
//! (RFC 4253 section 7.1).

use crate::crypto::{
    cipher::{CipherAlg, MacAlg},
    hostkey::{ed25519_available, HostKeyAlg},
    kex::KexAlg,
};
use crate::error::{Error, Result};
use crate::wire::{msg, Reader, Writer};

/// Pseudo-algorithms for "strict kex" (OpenSSH PROTOCOL, CVE-2023-48795).
pub const STRICT_KEX_CLIENT: &str = "kex-strict-c-v00@openssh.com";
pub const STRICT_KEX_SERVER: &str = "kex-strict-s-v00@openssh.com";

/// Whether a session uses SSH-level security.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    /// Normal key exchange, server authentication, encryption and MAC.
    Encrypted,
    /// Every algorithm is "none": no key exchange, encryption, integrity
    /// or authentication. Only for the Dev Tunnels "tunnel-relay-host" (V1)
    /// outer session, which runs inside an authenticated TLS WebSocket.
    None,
}

/// A parsed or locally built SSH_MSG_KEXINIT.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KexInit {
    pub cookie: [u8; 16],
    pub kex: Vec<String>,
    pub host_key: Vec<String>,
    pub cipher_c2s: Vec<String>,
    pub cipher_s2c: Vec<String>,
    pub mac_c2s: Vec<String>,
    pub mac_s2c: Vec<String>,
    pub compression_c2s: Vec<String>,
    pub compression_s2c: Vec<String>,
    pub language_c2s: Vec<String>,
    pub language_s2c: Vec<String>,
    pub first_kex_packet_follows: bool,
}

impl KexInit {
    /// Builds our KEXINIT with a random cookie. With `Security::Encrypted`
    /// the lists contain only the supported algorithms (never "none") plus
    /// the strict-kex marker for our role; `host_key_algs` is the list of
    /// signature algorithms we can produce (server) or accept (client).
    /// Ed25519 is client-only and omitted if the OpenSSL self-test fails.
    /// With `Security::None` every algorithm list is exactly `["none"]`.
    pub fn local(
        is_server: bool,
        security: Security,
        host_key_algs: &[HostKeyAlg],
    ) -> Result<Self> {
        let mut cookie = [0; 16];
        crate::crypto::random_bytes(&mut cookie)?;
        let names = |names: Vec<&str>| names.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let (kex, host_key, ciphers, macs) = match security {
            Security::Encrypted => {
                let mut kex = names(KexAlg::ALL.iter().map(|alg| alg.name()).collect());
                kex.push(
                    if is_server {
                        STRICT_KEX_SERVER
                    } else {
                        STRICT_KEX_CLIENT
                    }
                    .to_owned(),
                );
                (
                    kex,
                    names(
                        host_key_algs
                            .iter()
                            .filter(|&&alg| {
                                alg != HostKeyAlg::Ed25519 || (!is_server && ed25519_available())
                            })
                            .map(|alg| alg.name())
                            .collect(),
                    ),
                    names(CipherAlg::ALL.iter().map(|alg| alg.name()).collect()),
                    names(MacAlg::ALL.iter().map(|alg| alg.name()).collect()),
                )
            }
            Security::None => {
                let none = names(vec!["none"]);
                (none.clone(), none.clone(), none.clone(), none)
            }
        };
        Ok(Self {
            cookie,
            kex,
            host_key,
            cipher_c2s: ciphers.clone(),
            cipher_s2c: ciphers,
            mac_c2s: macs.clone(),
            mac_s2c: macs,
            compression_c2s: names(vec!["none"]),
            compression_s2c: names(vec!["none"]),
            language_c2s: Vec::new(),
            language_s2c: Vec::new(),
            first_kex_packet_follows: false,
        })
    }

    /// Parses a KEXINIT payload (including the message number). Fails on
    /// truncation, trailing data, or malformed name-lists.
    pub fn parse(payload: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(payload);
        if reader.u8()? != msg::KEXINIT {
            return Err(Error::Protocol("expected SSH_MSG_KEXINIT"));
        }
        let mut cookie = [0; 16];
        cookie.copy_from_slice(reader.bytes(16)?);
        let mut names = || -> Result<Vec<String>> {
            Ok(reader.name_list()?.into_iter().map(str::to_owned).collect())
        };
        let result = Self {
            cookie,
            kex: names()?,
            host_key: names()?,
            cipher_c2s: names()?,
            cipher_s2c: names()?,
            mac_c2s: names()?,
            mac_s2c: names()?,
            compression_c2s: names()?,
            compression_s2c: names()?,
            language_c2s: names()?,
            language_s2c: names()?,
            first_kex_packet_follows: reader.bool()?,
        };
        reader.u32()?;
        reader.finish()?;
        Ok(result)
    }

    /// Encodes the payload (including the message number); `reserved` is 0.
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::message(msg::KEXINIT);
        writer.raw(&self.cookie);
        for list in [
            &self.kex,
            &self.host_key,
            &self.cipher_c2s,
            &self.cipher_s2c,
            &self.mac_c2s,
            &self.mac_s2c,
            &self.compression_c2s,
            &self.compression_s2c,
            &self.language_c2s,
            &self.language_s2c,
        ] {
            writer.name_list(&list.iter().map(String::as_str).collect::<Vec<_>>());
        }
        writer.bool(self.first_kex_packet_follows).u32(0);
        writer.into_inner()
    }
}

/// Negotiated key exchange method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NegotiatedKex {
    /// The "none" method: no NEWKEYS, keys, or session identifier.
    None,
    Alg(KexAlg),
}

/// Result of algorithm negotiation for one key exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub kex: NegotiatedKex,
    /// `None` only with `NegotiatedKex::None`.
    pub host_key: Option<HostKeyAlg>,
    /// `None` only with `NegotiatedKex::None`.
    pub cipher_c2s: Option<CipherAlg>,
    pub cipher_s2c: Option<CipherAlg>,
    /// `None` for AEAD ciphers and with `NegotiatedKex::None`.
    pub mac_c2s: Option<MacAlg>,
    pub mac_s2c: Option<MacAlg>,
    /// Both sides advertised strict kex in their first KEXINIT.
    pub strict_kex: bool,
    /// The peer sent a guessed kex packet that does not match the
    /// negotiated method and must be ignored (RFC 4253 section 7).
    pub ignore_guessed_packet: bool,
}

impl Negotiated {
    /// The Microsoft SSH clients compare only key exchange, not host-key preference.
    pub(crate) fn use_kex_only_guess(&mut self, remote: &KexInit) {
        let kex = match self.kex {
            NegotiatedKex::None => "none",
            NegotiatedKex::Alg(algorithm) => algorithm.name(),
        };
        self.ignore_guessed_packet =
            remote.first_kex_packet_follows && remote.kex.first().map(String::as_str) != Some(kex);
    }
}

/// Negotiates algorithms. `local` must be our own KEXINIT (built with
/// `KexInit::local` for `security`). Picks the first client algorithm the
/// server also supports, per category. Requires compression "none". With
/// `Security::Encrypted`, "none" is never accepted for any category; with
/// `Security::None`, every category must negotiate "none".
/// `initial` is true for the first key exchange of the connection (strict
/// kex can only be enabled by the initial KEXINIT).
pub fn negotiate(
    is_server: bool,
    security: Security,
    local: &KexInit,
    remote: &KexInit,
    initial: bool,
) -> Result<Negotiated> {
    let (client, server) = if is_server {
        (remote, local)
    } else {
        (local, remote)
    };
    let mut negotiated = if security == Security::None {
        for (c, s, category) in [
            (&client.kex, &server.kex, "key exchange"),
            (&client.host_key, &server.host_key, "host key"),
            (&client.cipher_c2s, &server.cipher_c2s, "cipher"),
            (&client.cipher_s2c, &server.cipher_s2c, "cipher"),
            (&client.mac_c2s, &server.mac_c2s, "MAC"),
            (&client.mac_s2c, &server.mac_s2c, "MAC"),
            (
                &client.compression_c2s,
                &server.compression_c2s,
                "compression",
            ),
            (
                &client.compression_s2c,
                &server.compression_s2c,
                "compression",
            ),
        ] {
            if !has(c, "none") || !has(s, "none") {
                return Err(Error::NoCommonAlgorithm(category));
            }
        }
        Negotiated {
            kex: NegotiatedKex::None,
            host_key: None,
            cipher_c2s: None,
            cipher_s2c: None,
            mac_c2s: None,
            mac_s2c: None,
            strict_kex: false,
            ignore_guessed_packet: false,
        }
    } else {
        let kex = choose(&client.kex, &server.kex, KexAlg::from_name, "key exchange")?;
        let host_key = choose(
            &client.host_key,
            &server.host_key,
            HostKeyAlg::from_name,
            "host key",
        )?;
        let cipher_c2s = choose(
            &client.cipher_c2s,
            &server.cipher_c2s,
            CipherAlg::from_name,
            "cipher",
        )?;
        let cipher_s2c = choose(
            &client.cipher_s2c,
            &server.cipher_s2c,
            CipherAlg::from_name,
            "cipher",
        )?;
        let mac = |cipher: CipherAlg, c: &[String], s: &[String]| {
            if cipher.is_aead() {
                Ok(None)
            } else {
                choose(c, s, MacAlg::from_name, "MAC").map(Some)
            }
        };
        for (c, s) in [
            (&client.compression_c2s, &server.compression_c2s),
            (&client.compression_s2c, &server.compression_s2c),
        ] {
            if c.iter().find(|name| s.contains(name)).map(String::as_str) != Some("none") {
                return Err(Error::NoCommonAlgorithm("compression"));
            }
        }
        Negotiated {
            kex: NegotiatedKex::Alg(kex),
            host_key: Some(host_key),
            cipher_c2s: Some(cipher_c2s),
            cipher_s2c: Some(cipher_s2c),
            mac_c2s: mac(cipher_c2s, &client.mac_c2s, &server.mac_c2s)?,
            mac_s2c: mac(cipher_s2c, &client.mac_s2c, &server.mac_s2c)?,
            strict_kex: initial
                && has(&client.kex, STRICT_KEX_CLIENT)
                && has(&server.kex, STRICT_KEX_SERVER),
            ignore_guessed_packet: false,
        }
    };
    negotiated.ignore_guessed_packet = remote.first_kex_packet_follows
        && (client.kex.first() != server.kex.first()
            || client.host_key.first() != server.host_key.first());
    Ok(negotiated)
}

fn has(list: &[String], name: &str) -> bool {
    list.iter().any(|entry| entry == name)
}

fn choose<T>(
    client: &[String],
    server: &[String],
    parse: impl Fn(&str) -> Option<T>,
    category: &'static str,
) -> Result<T> {
    client
        .iter()
        .filter(|name| server.contains(name))
        .find_map(|name| parse(name))
        .ok_or(Error::NoCommonAlgorithm(category))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csharp(is_server: bool) -> Result<KexInit> {
        let mut init = KexInit::local(is_server, Security::Encrypted, HostKeyAlg::ALL)?;
        let names = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };
        init.kex = names(&[
            "ecdh-sha2-nistp384",
            "ecdh-sha2-nistp256",
            "diffie-hellman-group16-sha512",
            "diffie-hellman-group14-sha256",
        ]);
        init.kex.push(
            if is_server {
                "ext-info-s"
            } else {
                "ext-info-c"
            }
            .to_owned(),
        );
        init.host_key = names(&[
            "rsa-sha2-512",
            "rsa-sha2-256",
            "ecdsa-sha2-nistp384",
            "ecdsa-sha2-nistp256",
        ]);
        init.cipher_c2s = names(&["aes256-gcm@openssh.com", "aes256-cbc", "aes256-ctr"]);
        init.cipher_s2c = init.cipher_c2s.clone();
        init.mac_c2s = names(&[
            "hmac-sha2-512-etm@openssh.com",
            "hmac-sha2-256-etm@openssh.com",
            "hmac-sha2-512",
            "hmac-sha2-256",
        ]);
        init.mac_s2c = init.mac_c2s.clone();
        Ok(init)
    }

    #[test]
    fn encoding_is_strict_and_round_trips() -> Result<()> {
        for security in [Security::None, Security::Encrypted] {
            let init = KexInit::local(false, security, HostKeyAlg::ALL)?;
            let encoded = init.encode();
            assert_eq!(KexInit::parse(&encoded)?, init);
            for length in 0..encoded.len() {
                assert!(KexInit::parse(&encoded[..length]).is_err());
            }
            let mut trailing = encoded;
            trailing.push(0);
            assert!(KexInit::parse(&trailing).is_err());
            trailing[0] = 21;
            assert!(KexInit::parse(&trailing).is_err());
        }
        Ok(())
    }

    #[test]
    fn ed25519_client_offer_respects_provider_policy() -> Result<()> {
        let client = KexInit::local(false, Security::Encrypted, HostKeyAlg::ALL)?;
        let mut expected = vec![
            "ecdsa-sha2-nistp384",
            "ecdsa-sha2-nistp256",
            "rsa-sha2-512",
            "rsa-sha2-256",
        ];
        if ed25519_available() {
            expected.push("ssh-ed25519");
        }
        assert_eq!(client.host_key, expected);
        let server = KexInit::local(true, Security::Encrypted, HostKeyAlg::ALL)?;
        assert!(!has(&server.host_key, "ssh-ed25519"));
        let limited = KexInit::local(false, Security::Encrypted, &[HostKeyAlg::RsaSha256])?;
        assert_eq!(limited.host_key, ["rsa-sha2-256"]);
        Ok(())
    }

    #[test]
    fn ed25519_negotiation_requires_local_advertisement() -> Result<()> {
        let mut client = KexInit::local(false, Security::Encrypted, HostKeyAlg::ALL)?;
        let mut server = KexInit::local(true, Security::Encrypted, &[HostKeyAlg::RsaSha512])?;
        // Model a remote Ed25519-only server; our server only signs with RSA.
        server.host_key = vec!["ssh-ed25519".to_owned()];
        let selected = negotiate(false, Security::Encrypted, &client, &server, true);
        if ed25519_available() {
            assert_eq!(selected?.host_key, Some(HostKeyAlg::Ed25519));
        } else {
            assert!(matches!(
                selected,
                Err(Error::NoCommonAlgorithm("host key"))
            ));
        }
        client.host_key.retain(|name| name != "ssh-ed25519");
        assert!(matches!(
            negotiate(false, Security::Encrypted, &client, &server, true),
            Err(Error::NoCommonAlgorithm("host key"))
        ));
        Ok(())
    }

    #[test]
    fn csharp_defaults_and_client_preference() -> Result<()> {
        for is_server in [false, true] {
            let local = KexInit::local(is_server, Security::Encrypted, HostKeyAlg::ALL)?;
            let mut remote = csharp(!is_server)?;
            assert_eq!(
                negotiate(is_server, Security::Encrypted, &local, &remote, true)?,
                Negotiated {
                    kex: NegotiatedKex::Alg(KexAlg::EcdhNistp384),
                    // The client's preference wins: Rust prefers ECDSA, and
                    // older C# clients prefer RSA.
                    host_key: Some(if is_server {
                        HostKeyAlg::RsaSha512
                    } else {
                        HostKeyAlg::EcdsaNistp384
                    }),
                    cipher_c2s: Some(CipherAlg::Aes256Gcm),
                    cipher_s2c: Some(CipherAlg::Aes256Gcm),
                    mac_c2s: None,
                    mac_s2c: None,
                    strict_kex: false,
                    ignore_guessed_packet: false,
                }
            );
            remote.kex.swap(0, 1);
            assert_eq!(
                negotiate(is_server, Security::Encrypted, &local, &remote, true)?.kex,
                NegotiatedKex::Alg(if is_server {
                    KexAlg::EcdhNistp256
                } else {
                    KexAlg::EcdhNistp384
                })
            );
            remote.compression_s2c = vec!["zlib".to_owned()];
            assert!(matches!(
                negotiate(is_server, Security::Encrypted, &local, &remote, true),
                Err(Error::NoCommonAlgorithm("compression"))
            ));
        }
        Ok(())
    }

    #[test]
    fn security_modes_strict_kex_and_guesses() -> Result<()> {
        let client = KexInit::local(false, Security::Encrypted, HostKeyAlg::ALL)?;
        let mut server = KexInit::local(true, Security::Encrypted, HostKeyAlg::ALL)?;
        let none = KexInit::local(true, Security::None, &[])?;
        let result = negotiate(false, Security::None, &none, &none, true)?;
        assert_eq!(result.kex, NegotiatedKex::None);
        for security in [Security::None, Security::Encrypted] {
            assert!(negotiate(false, security, &client, &none, true).is_err());
        }
        assert!(negotiate(false, Security::Encrypted, &client, &server, true)?.strict_kex);
        assert!(!negotiate(false, Security::Encrypted, &client, &server, false)?.strict_kex);
        server.kex.retain(|name| name != STRICT_KEX_SERVER);
        assert!(!negotiate(false, Security::Encrypted, &client, &server, true)?.strict_kex);
        server.first_kex_packet_follows = true;
        assert!(
            !negotiate(false, Security::Encrypted, &client, &server, true)?.ignore_guessed_packet
        );
        server.kex.swap(0, 1);
        assert!(
            negotiate(false, Security::Encrypted, &client, &server, true)?.ignore_guessed_packet
        );
        server.kex.swap(0, 1);
        server.host_key.swap(0, 1);
        assert!(
            negotiate(false, Security::Encrypted, &client, &server, true)?.ignore_guessed_packet
        );
        Ok(())
    }

    #[test]
    fn macs_are_directional_and_unneeded_for_aead() -> Result<()> {
        let mut client = KexInit::local(false, Security::Encrypted, HostKeyAlg::ALL)?;
        let mut server = KexInit::local(true, Security::Encrypted, HostKeyAlg::ALL)?;
        server.mac_c2s.clear();
        negotiate(false, Security::Encrypted, &client, &server, true)?;
        client.cipher_c2s = vec!["aes256-ctr".to_owned()];
        assert!(negotiate(false, Security::Encrypted, &client, &server, true).is_err());
        server.mac_c2s = vec!["hmac-sha2-256-etm@openssh.com".to_owned()];
        let selected = negotiate(false, Security::Encrypted, &client, &server, true)?;
        assert_eq!(
            (selected.mac_c2s, selected.mac_s2c),
            (Some(MacAlg::HmacSha256Etm), None)
        );
        Ok(())
    }

    #[test]
    fn guess_uses_both_peer_preferences_unless_using_microsoft_compatibility() -> Result<()> {
        let server = KexInit::local(true, Security::Encrypted, &[HostKeyAlg::RsaSha512])?;
        let mut client = csharp(false)?;
        client.first_kex_packet_follows = true;
        client.kex.swap(0, 1);
        let mut negotiated = negotiate(true, Security::Encrypted, &server, &client, true)?;
        assert_eq!(negotiated.kex, NegotiatedKex::Alg(KexAlg::EcdhNistp256));
        assert!(negotiated.ignore_guessed_packet);
        negotiated.use_kex_only_guess(&client);
        assert!(!negotiated.ignore_guessed_packet);

        client.kex.swap(0, 1);
        client.host_key.insert(0, "ecdsa-sha2-nistp384".into());
        let mut negotiated = negotiate(true, Security::Encrypted, &server, &client, true)?;
        assert!(negotiated.ignore_guessed_packet);
        negotiated.use_kex_only_guess(&client);
        assert!(!negotiated.ignore_guessed_packet);
        Ok(())
    }
}
