//! The pairing XML documents, built on [`gs_proto::xml::Element`].
//!
//! Each document here is a **shape**, not a captured byte sequence. The element
//! and attribute names follow the documented GameStream exchange; the exact
//! bytes are pinned by the M0 trace corpus (M0-T5) and this module is where a
//! disagreement will be corrected. Building through the shared element type
//! keeps escaping correct and makes the shape testable.
//!
//! # Clean-room note
//!
//! Names come from public protocol documentation and captured traces, not from
//! a GPL implementation. See `THIRD_PARTY_NOTICES.md`.

use gs_proto::xml::{Element, XmlError};

/// Root element name for every pairing document.
pub const ROOT: &str = "root";

/// A hex-encoded byte string, as the protocol carries challenges.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Decode a hex string, tolerating uppercase.
///
/// # Errors
///
/// Returns [`XmlError::Malformed`] for an odd length or a non-hex character.
pub fn hex_decode(value: &str) -> Result<Vec<u8>, XmlError> {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(XmlError::Malformed);
    }
    (0..bytes.len())
        .step_by(2)
        .map(|index| {
            // A slice boundary can land inside a multi-byte UTF-8 character,
            // which would panic on `&str`; work on bytes and reject any pair
            // that is not two ASCII characters.
            let pair =
                std::str::from_utf8(&bytes[index..index + 2]).map_err(|_| XmlError::Malformed)?;
            u8::from_str_radix(pair, 16).map_err(|_| XmlError::Malformed)
        })
        .collect()
}

/// The host's certificate, served to an unpaired client.
///
/// The shape matches Sunshine and what Moonlight parses: `paired` is `1`, the
/// certificate is hex-encoded PEM in `plaincert`, and the status is an
/// attribute on the root element. A PEM string in a `<cert>` element makes
/// Moonlight abort the pairing flow.
#[must_use]
pub fn server_certificate(pem: &str) -> Element {
    Element::new(ROOT)
        .attr("status_code", "200")
        .child(Element::with_text("paired", "1"))
        .child(Element::with_text("plaincert", hex_encode(pem.as_bytes())))
}

/// The result of a pairing phase that carries no further data.
#[must_use]
pub fn status(ok: bool) -> Element {
    Element::new(ROOT)
        .attr("status_code", "200")
        .child(Element::with_text("paired", if ok { "1" } else { "0" }))
}

/// The client's challenge, if the client sent one in `client-challenge`.
#[must_use]
pub fn client_challenge(document: &Element) -> Option<Vec<u8>> {
    let challenge = document
        .find("client-challenge")
        .and_then(|element| element.find("challenge"))
        .or_else(|| document.find("challenge"))?;
    hex_decode(&challenge.text).ok()
}

/// The response to `/clientchallenge` and `/serverchallengeresp`.
///
/// Both phases carry a server challenge and the host's proof of the client's
/// challenge; a client polls the same response until pairing completes.
#[must_use]
pub fn challenge_response(challenge: &[u8], proof: &[u8]) -> Element {
    Element::new(ROOT).child(
        Element::new("challengeresp")
            .child(Element::with_text("challenge", hex_encode(challenge)))
            .child(Element::with_text("response", hex_encode(proof))),
    )
}

/// Phase-2 response for a real client that drives `/pair` by query keys.
///
/// Moonlight reads a single hex `challengeresponse` element; the clean-room
/// model carries the host challenge and its proof concatenated in that value.
#[must_use]
pub fn challengeresponse(challenge: &[u8], proof: &[u8]) -> Element {
    let mut bytes = challenge.to_vec();
    bytes.extend_from_slice(proof);
    Element::new(ROOT)
        .attr("status_code", "200")
        .child(Element::with_text("paired", "1"))
        .child(Element::with_text("challengeresponse", hex_encode(&bytes)))
}

/// Phase-3 response for a real client that drives `/pair` by query keys.
#[must_use]
pub fn pairingsecret(secret: &[u8]) -> Element {
    Element::new(ROOT)
        .attr("status_code", "200")
        .child(Element::with_text("paired", "1"))
        .child(Element::with_text("pairingsecret", hex_encode(secret)))
}

/// The client's proof of the server's challenge.
#[must_use]
pub fn client_pairing_secret(document: &Element) -> Option<Vec<u8>> {
    let secret = document
        .find("clientpairingsecret")
        .and_then(|element| element.find("secret"))
        .or_else(|| document.find("secret"))
        .or_else(|| document.find("response"))?;
    hex_decode(&secret.text).ok()
}

/// The client's certificate, if it sent one during pairing.
///
/// Some clients send the certificate in `/clientpairingsecret` rather than
/// presenting one on the TLS connection. The host accepts either source; the
/// certificate must still be a real one before a fingerprint can be trusted.
#[must_use]
pub fn client_certificate(document: &Element) -> Option<&str> {
    document
        .find("clientpairingsecret")
        .and_then(|element| element.find("cert"))
        .or_else(|| document.find("cert"))
        .map(|element| element.text.as_str())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let bytes = vec![0x00, 0x0f, 0xab, 0xff];
        let encoded = hex_encode(&bytes);
        assert_eq!(encoded, "000fabff");
        assert_eq!(hex_decode(&encoded).unwrap(), bytes);
        assert_eq!(hex_decode("000FABFF").unwrap(), bytes);
    }

    #[test]
    fn malformed_hex_is_rejected() {
        assert_eq!(hex_decode("abc"), Err(XmlError::Malformed));
        assert_eq!(hex_decode("zz"), Err(XmlError::Malformed));
        assert_eq!(hex_decode(""), Ok(Vec::new()));
        // Even byte length with a multi-byte character must be rejected, not
        // panic on a slice boundary inside the character.
        assert_eq!(hex_decode("\u{1F600}"), Err(XmlError::Malformed));
        assert_eq!(hex_decode("0\u{1F600}"), Err(XmlError::Malformed));
    }

    #[test]
    fn server_certificate_carries_the_pem_hex_encoded() {
        let document = server_certificate("-----BEGIN CERTIFICATE-----\nMIIB\n");
        let xml = document.to_xml().unwrap();
        let parsed = Element::parse(&xml).unwrap();
        assert_eq!(
            parsed
                .attributes
                .first()
                .map(|(k, v)| (k.as_str(), v.as_str())),
            Some(("status_code", "200"))
        );
        assert_eq!(parsed.child_text("paired"), Some("1"));
        let pem = hex_decode(parsed.child_text("plaincert").unwrap()).unwrap();
        assert!(
            String::from_utf8(pem)
                .unwrap()
                .contains("BEGIN CERTIFICATE")
        );
    }

    #[test]
    fn challenge_response_round_trips_through_xml() {
        let document = challenge_response(&[1, 2, 3], &[4, 5, 6]);
        let parsed = Element::parse(&document.to_xml().unwrap()).unwrap();
        let response = parsed.find("challengeresp").unwrap();
        assert_eq!(response.child_text("challenge"), Some("010203"));
        assert_eq!(response.child_text("response"), Some("040506"));
    }

    #[test]
    fn real_client_pair_phases_use_single_value_elements() {
        let phase2 =
            Element::parse(&challengeresponse(&[1, 2], &[3, 4]).to_xml().unwrap()).unwrap();
        assert_eq!(phase2.child_text("paired"), Some("1"));
        assert_eq!(phase2.child_text("challengeresponse"), Some("01020304"));

        let phase3 = Element::parse(&pairingsecret(&[5, 6]).to_xml().unwrap()).unwrap();
        assert_eq!(phase3.child_text("paired"), Some("1"));
        assert_eq!(phase3.child_text("pairingsecret"), Some("0506"));
    }

    #[test]
    fn client_challenge_accepts_nested_and_flat_shapes() {
        let nested = Element::parse(
            "<root><client-challenge><challenge>0a0b</challenge></client-challenge></root>",
        )
        .unwrap();
        assert_eq!(client_challenge(&nested), Some(vec![0x0a, 0x0b]));

        let flat = Element::parse("<root><challenge>0c0d</challenge></root>").unwrap();
        assert_eq!(client_challenge(&flat), Some(vec![0x0c, 0x0d]));

        assert_eq!(client_challenge(&Element::new(ROOT)), None);
    }

    #[test]
    fn client_secret_and_certificate_are_optional() {
        let with = Element::parse(
            "<root><clientpairingsecret><secret>0f</secret><cert>PEM</cert></clientpairingsecret></root>",
        )
        .unwrap();
        assert_eq!(client_pairing_secret(&with), Some(vec![0x0f]));
        assert_eq!(client_certificate(&with), Some("PEM"));

        let empty = Element::new(ROOT);
        assert_eq!(client_pairing_secret(&empty), None);
        assert_eq!(client_certificate(&empty), None);
    }

    #[test]
    fn status_reports_paired_as_a_flag() {
        assert_eq!(
            status(true).to_xml().unwrap(),
            "<root status_code=\"200\"><paired>1</paired></root>"
        );
        assert_eq!(
            status(false).to_xml().unwrap(),
            "<root status_code=\"200\"><paired>0</paired></root>"
        );
    }
}
