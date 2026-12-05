//! Operator ingestion of exact signed bytes. Trust policy is local deployment configuration.
use super::*;
use ed25519_dalek::{Signature, VerifyingKey};
use std::collections::BTreeMap;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    pub keys: BTreeMap<String, TrustedKey>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedKey {
    pub public_key_hex: String,
    pub provider: String,
    pub org: String,
    pub product: String,
    pub hosts: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub key_id: String,
    pub payload: String,
    pub signature_hex: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    event_id: uuid::Uuid,
    org: String,
    product: String,
    card_id: uuid::Uuid,
    card_revision: i64,
    issued_at: i64,
    expires_at: i64,
    evidence: evidence::VerifiedEvidence,
    #[serde(default)]
    revoke: bool,
}
impl Trust {
    fn verify(&self, envelope: &Envelope, now: i64) -> Result<Payload, Error> {
        if envelope.payload.len() > 16384 || envelope.signature_hex.len() != 128 {
            return Err(Error::Invalid);
        }
        let trust = self.keys.get(&envelope.key_id).ok_or(Error::Denied)?;
        let key: [u8; 32] = hex::decode(&trust.public_key_hex)
            .map_err(|_| Error::Invalid)?
            .try_into()
            .map_err(|_| Error::Invalid)?;
        let signature = Signature::from_slice(
            &hex::decode(&envelope.signature_hex).map_err(|_| Error::Invalid)?,
        )
        .map_err(|_| Error::Invalid)?;
        VerifyingKey::from_bytes(&key)
            .map_err(|_| Error::Invalid)?
            .verify_strict(envelope.payload.as_bytes(), &signature)
            .map_err(|_| Error::Denied)?;
        let payload: Payload =
            serde_json::from_str(&envelope.payload).map_err(|_| Error::Invalid)?;
        if payload.org != trust.org
            || payload.product != trust.product
            || payload.evidence.provider != trust.provider
            || payload.issued_at > now
            || payload.expires_at <= now
            || payload
                .expires_at
                .checked_sub(payload.issued_at)
                .is_none_or(|n| !(1..=900).contains(&n))
        {
            return Err(Error::Denied);
        }
        payload.evidence.validate(&trust.hosts)?;
        Ok(payload)
    }
    pub async fn ingest(
        &self,
        k: &Knowledge,
        operator: &Actor,
        envelope: Envelope,
        now: i64,
    ) -> Result<(), Error> {
        let payload = self.verify(&envelope, now)?;
        if operator.org != payload.org {
            return Err(Error::Denied);
        }
        let hosts = &self.keys.get(&envelope.key_id).ok_or(Error::Denied)?.hosts;
        k.attest_event(
            operator,
            &payload.product,
            payload.card_id,
            payload.card_revision,
            payload.evidence,
            hosts,
            payload.event_id,
            payload.revoke,
        )
        .await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    #[test]
    fn pinned_signature_scope_and_expiry_are_mandatory() {
        let signing = SigningKey::from_bytes(&[7; 32]);
        let trust:Trust=serde_json::from_value(json!({"keys":{"ci":{"public_key_hex":hex::encode(signing.verifying_key().as_bytes()),"provider":"ci","org":"team","product":"product","hosts":["example.org"]}}})).unwrap();
        let payload=json!({"event_id":uuid::Uuid::new_v4(),"org":"team","product":"product","card_id":uuid::Uuid::new_v4(),"card_revision":1,"issued_at":100,"expires_at":200,"evidence":{"provider":"ci","reference":"https://example.org/build/1","code_revision":"abcdef123","kind":"tests_verified","metadata":{"passed":true,"command":"cargo test","executed_at":"synthetic","environment":"synthetic"}}}).to_string();
        let mut envelope = Envelope {
            key_id: "ci".into(),
            signature_hex: hex::encode(signing.sign(payload.as_bytes()).to_bytes()),
            payload,
        };
        assert!(trust.verify(&envelope, 150).is_ok());
        assert!(trust.verify(&envelope, 200).is_err());
        assert!(trust.verify(&envelope, 99).is_err());
        envelope.payload.push(' ');
        assert!(trust.verify(&envelope, 150).is_err());
        envelope.payload.pop();
        envelope.key_id = "unknown".into();
        assert!(trust.verify(&envelope, 150).is_err());
    }
    /// Signed with ed25519-dalek 2.2.0 (curve25519-dalek 4.1.3) from seed [7; 32]. Envelopes
    /// signed before the RUSTSEC-2026-0620 upgrade must still verify byte for byte.
    #[test]
    fn envelopes_signed_by_ed25519_dalek_2_still_verify() {
        let trust:Trust=serde_json::from_value(json!({"keys":{"ci":{"public_key_hex":"ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c","provider":"ci","org":"team","product":"product","hosts":["example.org"]}}})).unwrap();
        let payload = r#"{"event_id":"33333333-3333-4333-8333-333333333333","org":"team","product":"product","card_id":"44444444-4444-4444-8444-444444444444","card_revision":1,"issued_at":100,"expires_at":200,"evidence":{"provider":"ci","reference":"https://example.org/build/1","code_revision":"abcdef123","kind":"tests_verified","metadata":{"passed":true,"command":"cargo test","executed_at":"synthetic","environment":"synthetic"}}}"#;
        let signature_hex = "50520f55e34b5db64610e5d1ef98d31ac492fd16556b4dd05d37a21604ec1fd617791b9f1341bf48c9264d3ccace5cfb5a84e05080aea3a658f407814942120f";
        let mut envelope = Envelope {
            key_id: "ci".into(),
            payload: payload.into(),
            signature_hex: signature_hex.into(),
        };
        assert!(trust.verify(&envelope, 150).is_ok());
        assert_eq!(
            hex::encode(
                SigningKey::from_bytes(&[7; 32])
                    .sign(payload.as_bytes())
                    .to_bytes()
            ),
            signature_hex
        );
        envelope.signature_hex.replace_range(0..2, "51");
        assert!(trust.verify(&envelope, 150).is_err());
    }
}
