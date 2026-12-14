// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Key derivation (RFC 4253 section 7.2) through OpenSSL 3 EVP_KDF SSHKDF.
//! The provider receives K as a complete SSH mpint (length and sign byte
//! included), not a bare integer. Temporary encodings and outputs are
//! cleansed by Secret; algorithm fetching preserves provider properties.

use super::{hash::HashAlg, ossl, secret::Secret};
use crate::error::{Error, Result};
use crate::wire::Writer;

/// Derives `len` bytes of key material:
/// `K1 = HASH(K || H || letter || session_id)`,
/// `Kn = HASH(K || H || K1 || ... || Kn-1)`, truncated to `len`, where `K`
/// is the shared secret encoded as an SSH mpint (`shared_secret` holds the
/// unsigned big-endian value).
pub fn derive_key(
    hash: HashAlg,
    shared_secret: &Secret,
    exchange_hash: &[u8],
    letter: u8,
    session_id: &[u8],
    len: usize,
) -> Result<Secret> {
    if shared_secret.len() >= u32::MAX as usize {
        return Err(Error::Crypto("shared secret too large"));
    }
    let mut encoded = Writer::new();
    encoded.mpint_unsigned(shared_secret.as_bytes());
    let encoded = Secret::new(encoded.into_inner());
    ossl::sshkdf(hash, &encoded, exchange_hash, letter, session_id, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Reader;

    // The pre-provider RFC 4253 composition is retained only as an oracle.
    fn composed_key(
        hash: HashAlg,
        shared_secret: &Secret,
        exchange_hash: &[u8],
        letter: u8,
        session_id: &[u8],
        len: usize,
    ) -> Result<Secret> {
        let mut encoded = Writer::new();
        encoded.mpint_unsigned(shared_secret.as_bytes());
        let encoded = Secret::new(encoded.into_inner());
        let mut output = Secret::new(vec![0; len]);
        let mut written = 0;
        while written < len {
            let digest = Secret::new(if written == 0 {
                hash.digest(&[encoded.as_bytes(), exchange_hash, &[letter], session_id])?
            } else {
                hash.digest(&[
                    encoded.as_bytes(),
                    exchange_hash,
                    &output.as_bytes()[..written],
                ])?
            });
            let count = digest.len().min(len - written);
            output.as_mut_bytes()[written..written + count]
                .copy_from_slice(&digest.as_bytes()[..count]);
            written += count;
        }
        Ok(output)
    }

    #[test]
    fn provider_matches_composition_for_random_inputs() -> Result<()> {
        for hash in [HashAlg::Sha256, HashAlg::Sha384, HashAlg::Sha512] {
            for prefix in 0..4 {
                let mut secret = Secret::new(vec![0; 256 + prefix]);
                crate::crypto::random_bytes(&mut secret.as_mut_bytes()[prefix..])?;
                let mut h = vec![0; hash.digest_len()];
                let mut session_id = vec![0; hash.digest_len()];
                crate::crypto::random_bytes(&mut h)?;
                crate::crypto::random_bytes(&mut session_id)?;
                for letter in b'A'..=b'F' {
                    for len in [
                        0,
                        1,
                        hash.digest_len() - 1,
                        hash.digest_len(),
                        hash.digest_len() + 1,
                        hash.digest_len() * 3 + 7,
                    ] {
                        assert_eq!(
                            derive_key(hash, &secret, &h, letter, &session_id, len)?.as_bytes(),
                            composed_key(hash, &secret, &h, letter, &session_id, len)?.as_bytes(),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_key_types() {
        let secret = Secret::new(vec![1; 32]);
        for letter in [0, b'@', b'G', 255] {
            assert!(matches!(
                derive_key(HashAlg::Sha256, &secret, &[2; 32], letter, &[3; 32], 16),
                Err(Error::Crypto("invalid SSHKDF key type"))
            ));
        }
    }

    fn hex(text: &str) -> Result<Vec<u8>> {
        let text = if text.len() % 2 == 0 {
            text.to_owned()
        } else {
            format!("0{text}")
        };
        (0..text.len())
            .step_by(2)
            .map(|offset| {
                u8::from_str_radix(&text[offset..offset + 2], 16)
                    .map_err(|_| Error::Protocol("invalid test vector hex"))
            })
            .collect()
    }

    fn fixed(text: &str, len: usize) -> Result<Vec<u8>> {
        let bytes = hex(text)?;
        if bytes.len() > len {
            return Err(Error::Protocol("test vector too long"));
        }
        let mut output = vec![0; len - bytes.len()];
        output.extend(bytes);
        Ok(output)
    }

    #[test]
    fn nist_acvp_a_through_f() -> Result<()> {
        // usnistgov/ACVP-Server, gen-val/json-files/kdf-components-ssh-1.0/
        // prompt.json + expectedResults.json: tgId 18/tcId 341 (SHA2-256,
        // AES-256), tgId 19/tcIds 361, 362 (SHA2-384, AES-256) and
        // tgId 20/tcId 381 (SHA2-512, AES-256).
        // https://pages.nist.gov/ACVP/draft-celi-acvp-kdf-ssh.html#section-8.2
        // specifies that k already includes the SSH mpint wire encoding.
        let vectors = [
            (
                HashAlg::Sha256,
                concat!(
                    "000001005DA23ADBF80CF0854E0BA68B601C5BBBA1080FFEFAA7981D29164983A71F44CB",
                    "384614AEEB4E986F2B117ABA7DB363ED913353CC00B7597151262A917B1B96C9C5243FC40",
                    "AECEEF5D510B65319EA4454A7C59F3EE80AF0770A1E9BDA446D7FE16493A4C1080AB330",
                    "713CD7F02F638FEC016FFFFBFDFB5C6AE547CEBD1D6031AC01E5B7A9D745C3A6C19D394",
                    "574D5BED9DCB83A761A80C71C3D7B06CBB174CEAB814CC6ED3D6CA53BE5197CC4189AE6",
                    "EC128032EB0BB3F8C7D3F4157C81A9C03D6251DF5AC1D1590EA4462913489A1152F887",
                    "7571B230FD60A788BF977B49820F2CC45F29ECDE7388F2E51B08139F50928C90C603B9ED",
                    "02C17BCB39355A4BF4BF"
                ),
                "E24E1D3D9322D03824ACE6F75330AD905F2C16D3215F894DA30D8B3488357F12",
                "2F667969644F10D22C664E0A2E68ACC36E7BE9470213794D2F6C7FDA7FE74AF5",
                [
                    "CEA3791168EAD23442C299D8C215E58E",
                    "7AAD89C43360506D67C84A8317267932",
                    "4CDDEE2C8AE8EA01581B2036D70EE0FE4E57F8E5536CC0542C86099EAC38C7A1",
                    "227BBD13F70C226F81BEFAE15439B02CFF10CEB725E82B31351B9C6D578D25BD",
                    "89046D3F2C9AF8389986649CDA1CDB97A0D18F2F6B89A1B8BBD88F5C84EA52FC",
                    "F950C23406878DFD76112D325FDE23A60EDC9B9817DF6C4F368CF5A08183B6D9",
                ],
            ),
            (
                HashAlg::Sha384,
                concat!(
                    "0000010100A834C9B0CC70D89ECC0CB84CF4D1B071FE1434E575AB627C17933556BADD6300",
                    "6E55C862798ADD094451A8BE477B03D8D29F79A89378DF7096433BA97A1CEF75CAFFC8F7AA",
                    "821177BCC85E541BF9C0523CB073A9522DFF364C72E58A0299D2A2A5C3B807CE3F884549CCD",
                    "693AF2BE27BCE3D434CBE95388207963632C85A43925B0D80FE758E907FFC313F8BB006CD83",
                    "A5ADE5452C2DAF26C22D965EBF85778857879A7CAE8829B3836F7A6EBBFAB09DF4F6B73FE",
                    "39B19F58A2E869F4213EF77A0FA8661A3C1795DEDC8E146233A5449CCD871AEFC1882DDE83",
                    "E3E28E5167C64B59DA910447D7566A4B45866790233C8576BB6BE78A414490ACADF19281E1145"
                ),
                concat!(
                    "C2D0B1EDE7842E348B62CFA0DAEB032DB266C6C47E1C1056482261F6B1088CC8",
                    "D55FDBFC5BCA646FA37BE59B45930A89"
                ),
                concat!(
                    "37C2D7E055F2C251AAF142C329055940A55A3ADCC87C7C2AF93484EFF92D17FEA",
                    "8DEFDC98AEE4BE828B183C123039B79"
                ),
                [
                    "D1FF55B247689F2750B910BE0C05DA63",
                    "6FED2301A3B2FDF4C579496C4038E31B",
                    "8F3DF911DB0315BA9394F3DFDDCB35F637D3ECAE68A7E668241E98A124ED032B",
                    "02BE637CB87150D1B9D34F5D84E6487D7EFFD77CE62F440F5A4E396CB5BDFEBD",
                    concat!(
                        "DDF6F3F5C45A359FC24731A6A24080AEF4B789EC20110F7BDA4BF57233A23EEB",
                        "7EB0107B4A3C419F9ABA1353DFA0D65E"
                    ),
                    concat!(
                        "8FC311A16C2FEF7FD4B5A8168EC0B0E423A518FDA8E57D37F09A5369A1EB4460",
                        "56EDDFE578BA0342D207032AF8E12F8B"
                    ),
                ],
            ),
            (
                HashAlg::Sha384,
                concat!(
                    "000001007EB8645B04D3B402DDD92AAE3C6B988F424E8C75AD899CC03D5E073E34EF63D7",
                    "AA2BB5061F957AFC7D602C9C7043416DD4B4C88BE52B9033BE83F17ED031620A759BF17",
                    "ED86D430BDA72A03DBD5B442FDDD87096F9D8739CA98E7463A0546E1E9DE9F7B5721E45",
                    "454BC26458C73AC133E792D33F4F00F36C50639D1EB28ECD3ECA68787E8E2BC1B017C097",
                    "ED45C3FF47AC27F26E933886166886E033CF5D05E2B0AA1BC7816D5AD9006678D6175CF2",
                    "31966C7BB8717EE8E630FAECE904C1179096AE4A38F496B327DF63EC7B1FB710546FE5F4",
                    "E6ED9C91FAE2105E35953A3CEDE2978E27B162168B5369540278CBF68F2F812441AEF927",
                    "25D6FB9B0B22079034"
                ),
                concat!(
                    "4F3AD97AA85905020F69267FF4480BE45CE159338A311289ACFCEE496D8F532B6",
                    "F07B3A2FFAF05E365967FD9270D8064"
                ),
                concat!(
                    "F6C2A2881E70D2D79987D980CFDDE2D7AF315495446A7FEA04F0136A971B5323",
                    "89320C4DC69E608376344AD408D964AC"
                ),
                [
                    "537707A8FE9219679642C6E8856657E0",
                    "095FF588403DE1F30C15F6AEA1CEB0BE",
                    "ADAFA7948B25CC4F8FF30D31AA3232A48D962A9BAC407A95E37D6376E873283D",
                    "E0600FC73EDC86B56537F7F773CF46936565005142AB4AD147E44C82AAC9784B",
                    concat!(
                        "96FD84BBD9D571F4E982AA4A657C5E6E6AA7923AEDEEAEF0B8B37394DD999864",
                        "A7CF3C90541B45923320AF53F6E16EBE"
                    ),
                    concat!(
                        "2F6917A0879C00B267E54297AC3BE70353CB4F7FD56BC88F9D1858D9E873D567C",
                        "68D42C012520FAF686FC8196AE9CD5D"
                    ),
                ],
            ),
            (
                HashAlg::Sha512,
                concat!(
                    "0000010100E56C14EA449028FE54FB83FFEE806527E9F420F50A0A72A695DE0C2A0FB988BA",
                    "20D5EB093269DFFD8CBCB2D8250013444EF03516954E4CD0754653238DB4BB06D4A80001C5",
                    "B3181E0AB54457DBE7EDE9029ADFCBC05C6321D7B0BD4A88EAB2D0148DC012EA15DF2DBBF",
                    "572F87024813291DC0E4085CF9494BBEA17A4E1D3147DADB47B5C1A7EC510DA649B54F11",
                    "E0CEE559E1E9D6760848FEADB90AF26B991574A63177C13D6D1AF7976A0095F7F704C9A3D",
                    "5E732A5FE1C5308E33EB2D3E867B6EFBD4616BA62CB31149FC4925B51E1EC7BEEEAC350",
                    "0521EC582223F89E3F975BFC6BF7E9D370A88EA93737D7EA64853CEBDCF26B446412D7971",
                    "98762E164685"
                ),
                concat!(
                    "9ABB21CF1801A30C8F7AC9096A58B3914CAD950493BA4841466C6545C79425059",
                    "2AA9A7C0110648C3621E66BA30A80EBDD96B1A7667E6B343723E07C8EDA2D76"
                ),
                concat!(
                    "BF22F61419D624638058F1B10B610A717F6357674556D21BC22F2B3417D31F8D2",
                    "0765363A1BA04AB3C884041C970C4B6F7328D2C2261C3138597CF1D8160ECC0"
                ),
                [
                    "177C0E9B5BFB63E081E33140A85392EF",
                    "18B353BCB80732D70669413A0C77E8E9",
                    "6416E11601E683EFBDEAAD742C4D96F7A9496021BB03484A4517E5FB2D9E87BF",
                    "4DF91B2619C1C230CC288271E3962AB7814BBFEDAE6F79F5F28B12719E73B677",
                    concat!(
                        "BAC639C0ADF545DD3AAB1B9BF1100ED281C342893E4D92E67494B6690EDC751F",
                        "566D07EC993181B9A915B5B190CA7C993A08E24DF0D2EAE296A4C4D82A640056"
                    ),
                    concat!(
                        "96FD13B9D0CD222C0833EE6CF05445B44503ED49159C70136E13462942D6B90F0",
                        "EB7A4FA962954377F9D53BEAD42696425CD3E4855545C3C702A7771FEB00696"
                    ),
                ],
            ),
        ];
        for (hash, k, h, session_id, expected) in vectors {
            let k = hex(k)?;
            let mut reader = Reader::new(&k);
            let secret = Secret::new(reader.mpint_positive()?.to_vec());
            reader.finish()?;
            let h = fixed(h, hash.digest_len())?;
            let session_id = fixed(session_id, hash.digest_len())?;
            let lengths = [16, 16, 32, 32, hash.digest_len(), hash.digest_len()];
            let actual: Vec<Vec<u8>> = (b'A'..=b'F')
                .zip(lengths)
                .map(|(letter, len)| {
                    derive_key(hash, &secret, &h, letter, &session_id, len)
                        .map(|key| key.as_bytes().to_vec())
                })
                .collect::<Result<_>>()?;
            let expected = expected
                .into_iter()
                .zip(lengths)
                .map(|(value, len)| fixed(value, len))
                .collect::<Result<Vec<_>>>()?;
            assert_eq!(actual, expected);

            // These ACVP groups do not require extension. Exercise K2 and K3
            // separately from the fixed answers using RFC 4253 section 7.2.
            let first = Secret::new(hash.digest(&[&k, &h, b"C", &session_id])?);
            let second = Secret::new(hash.digest(&[&k, &h, first.as_bytes()])?);
            let third = Secret::new(hash.digest(&[&k, &h, first.as_bytes(), second.as_bytes()])?);
            let mut extended = first.as_bytes().to_vec();
            extended.extend_from_slice(second.as_bytes());
            extended.push(third.as_bytes()[0]);
            assert_eq!(
                derive_key(
                    hash,
                    &secret,
                    &h,
                    b'C',
                    &session_id,
                    hash.digest_len() * 2 + 1
                )?
                .as_bytes(),
                extended
            );
            assert_eq!(
                derive_key(hash, &secret, &h, b'A', &session_id, 0)?.len(),
                0
            );
        }
        Ok(())
    }
}
