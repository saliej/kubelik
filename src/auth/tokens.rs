//! Tokens of ServiceAccounts: JSON Web Tokens (RFC 7519), signed with ES256.
//!
//! A signature alone is not enough. The ServiceAccount still has to exist, and so does the Pod or
//! the Secret that the token was issued for.

use std::fmt;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
    UnparsedPublicKey,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::Identity;
use crate::api::document::{at, items, parse_timestamp, text};
use crate::api::{ApiError, NODES, PODS, Registry, Resource, SECRETS, SERVICE_ACCOUNTS, Scope};

/// Identifies this cluster, and is the audience of tokens for its API server.
pub(crate) const ISSUER: &str = "https://kubernetes.default.svc.cluster.local";
/// Where the server has the keys that tokens can be checked with.
pub(crate) const KEYS_PATH: &str = "/openid/v1/jwks";
const ALGORITHM: &str = "ES256";
const MAX_LENGTH: usize = 16 * 1024;
/// Tokens of a Pod stay valid for a moment after its end, so that it can clean up.
const LEEWAY: Duration = Duration::seconds(60);

/// The types of objects that a token can be bound to.
const BOUND: [(&str, &Resource); 3] = [("pod", &PODS), ("secret", &SECRETS), ("node", &NODES)];

#[derive(Debug, thiserror::Error)]
#[error("the key for tokens is not usable: {0}")]
pub struct KeyError(String);

/// Create a key in the PEM form of PKCS #8.
pub(crate) fn new_key() -> Result<String, rcgen::Error> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    Ok(key.serialize_pem())
}

/// Signs and checks tokens.
pub struct Issuer {
    key: EcdsaKeyPair,
    key_id: String,
}

impl fmt::Debug for Issuer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_id = &self.key_id;
        formatter
            .debug_struct("Issuer")
            .field("key_id", key_id)
            .finish_non_exhaustive()
    }
}

/// What a token says.
pub(crate) struct Grant<'a> {
    /// The ServiceAccount.
    pub(crate) account: &'a Value,
    /// The token becomes invalid together with this object.
    pub(crate) bound: Option<&'a Value>,
    /// The node of the Pod in `bound`, if that is known.
    pub(crate) node: Option<&'a Value>,
    /// Who should accept the token. Empty for the API server.
    pub(crate) audiences: Vec<String>,
    /// Only tokens in Secrets are valid without a limit.
    pub(crate) lifetime: Option<Duration>,
}

impl Issuer {
    /// Use a key in the PKCS #8 format.
    pub fn from_pem(pem: &str) -> Result<Self, KeyError> {
        let key = rcgen::KeyPair::from_pem(pem).map_err(|error| KeyError(error.to_string()))?;
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, key.serialized_der())
            .map_err(|error| KeyError(error.to_string()))?;
        let key_id = URL_SAFE_NO_PAD.encode(digest(&SHA256, key.public_key().as_ref()));
        Ok(Self { key, key_id })
    }

    #[cfg(test)]
    pub(crate) fn random() -> Self {
        Self::from_pem(&new_key().expect("key")).expect("issuer")
    }

    /// Describe the issuer for programs that check tokens themselves (OpenID Connect Discovery).
    pub(crate) fn configuration() -> Value {
        json!({
            "issuer": ISSUER,
            "jwks_uri": format!("{ISSUER}{KEYS_PATH}"),
            "response_types_supported": ["id_token"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": [ALGORITHM],
        })
    }

    /// The public key, as a JSON Web Key Set (RFC 7517).
    pub(crate) fn keys(&self) -> Value {
        // One byte for the format, and then both coordinates.
        let point = self.key.public_key().as_ref();
        let (x, y) = point[1..].split_at((point.len() - 1) / 2);
        json!({"keys": [{
            "use": "sig",
            "kty": "EC",
            "kid": self.key_id,
            "crv": "P-256",
            "alg": ALGORITHM,
            "x": URL_SAFE_NO_PAD.encode(x),
            "y": URL_SAFE_NO_PAD.encode(y),
        }]})
    }

    pub(crate) fn issue(&self, grant: &Grant, now: OffsetDateTime) -> Result<String, ApiError> {
        let account = &grant.account["metadata"];
        let (namespace, name) = (text(account, &["namespace"]), text(account, &["name"]));
        let mut private = json!({
            "namespace": namespace,
            "serviceaccount": {"name": name, "uid": account["uid"]},
        });
        if let Some(bound) = grant.bound {
            let kind = text(bound, &["kind"]).to_lowercase();
            private[kind] = reference(bound);
            let node = text(bound, &["spec", "nodeName"]);
            if !node.is_empty() {
                private["node"] = grant.node.map_or_else(|| json!({"name": node}), reference);
            }
        }
        let audiences = match grant.audiences.as_slice() {
            [] => json!([ISSUER]),
            audiences => json!(audiences),
        };
        let mut claims = json!({
            "iss": ISSUER,
            "sub": super::service_account_user(namespace, name),
            "aud": audiences,
            "iat": now.unix_timestamp(),
            "nbf": now.unix_timestamp(),
            "jti": Uuid::new_v4().to_string(),
            "kubernetes.io": private,
        });
        if let Some(lifetime) = grant.lifetime {
            claims["exp"] = (now + lifetime).unix_timestamp().into();
        }
        let header = json!({"alg": ALGORITHM, "kid": self.key_id, "typ": "JWT"});
        let encode = |part: &Value| URL_SAFE_NO_PAD.encode(part.to_string());
        let message = format!("{}.{}", encode(&header), encode(&claims));
        let signature = self
            .key
            .sign(&SystemRandom::new(), message.as_bytes())
            .map_err(|error| ApiError::internal(&error))?;
        Ok(format!(
            "{message}.{}",
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        ))
    }

    /// Check signature, time, and audience. Returns the claims, and the audiences that both sides
    /// have in common.
    fn verify(
        &self,
        token: &str,
        audiences: &[String],
        now: OffsetDateTime,
    ) -> Option<(Value, Vec<String>)> {
        if token.len() > MAX_LENGTH {
            return None;
        }
        let (message, signature) = token.rsplit_once('.')?;
        let (header, claims) = message.split_once('.')?;
        let decode = |part: &str| -> Option<Value> {
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).ok()?).ok()
        };
        // The header is not trusted to choose how the token is checked.
        let header = decode(header)?;
        if header["alg"] != ALGORITHM || header["kid"] != self.key_id {
            return None;
        }
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        let public = self.key.public_key().as_ref();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public)
            .verify(message.as_bytes(), &signature)
            .ok()?;

        let claims = decode(claims)?;
        let now = now.unix_timestamp();
        let is_valid = claims["iss"] == ISSUER
            && claims["nbf"].as_i64()? <= now
            && match &claims["exp"] {
                Value::Null => !claims["kubernetes.io"]["secret"].is_null(),
                end => end.as_i64()? > now,
            };
        let common = items(&claims["aud"]).iter().filter_map(Value::as_str);
        let common: Vec<_> = common
            .filter(|audience| audiences.iter().any(|wanted| wanted == audience))
            .map(str::to_owned)
            .collect();
        (is_valid && !common.is_empty()).then_some((claims, common))
    }

    /// Find out whose token this is. `None` if it is not valid.
    pub(crate) fn identify(
        &self,
        registry: &Registry,
        token: &str,
        audiences: &[String],
        now: OffsetDateTime,
    ) -> Result<Option<(Identity, Vec<String>)>, ApiError> {
        let Some((claims, audiences)) = self.verify(token, audiences, now) else {
            return Ok(None);
        };
        let private = &claims["kubernetes.io"];
        let namespace = text(private, &["namespace"]);
        let exists =
            |resource, reference: &Value| exists(registry, resource, namespace, reference, now);
        if !exists(&SERVICE_ACCOUNTS, &private["serviceaccount"])? {
            return Ok(None);
        }
        let name = text(private, &["serviceaccount", "name"]);
        let mut identity = Identity::service_account(namespace, name);
        let id = format!("JTI={}", text(&claims, &["jti"]));
        identity.extra["authentication.kubernetes.io/credential-id"] = json!([id]);
        text(private, &["serviceaccount", "uid"]).clone_into(&mut identity.uid);
        for (kind, resource) in BOUND {
            let reference = &private[kind];
            // The node of a Pod is only a hint. The token depends on the Pod itself.
            let is_hint = kind == "node" && !private["pod"].is_null();
            if !reference["uid"].is_null() && !is_hint && !exists(resource, reference)? {
                return Ok(None);
            }
            for key in ["name", "uid"] {
                if let Some(value) = reference[key].as_str().filter(|_| kind != "secret") {
                    let key = format!("authentication.kubernetes.io/{kind}-{key}");
                    identity.extra[key] = json!([value]);
                }
            }
        }
        Ok(Some((identity, audiences)))
    }

    /// Whether a token still says what `grant` does, and has enough time left.
    pub(crate) fn is_fresh(&self, token: &str, grant: &Grant, now: OffsetDateTime) -> bool {
        let default = [ISSUER.to_owned()];
        let audiences = match grant.audiences.as_slice() {
            [] => &default,
            audiences => audiences,
        };
        let Some((claims, common)) = self.verify(token, audiences, now) else {
            return false;
        };
        let private = &claims["kubernetes.io"];
        let is_same = |object: &Value| {
            let kind = text(object, &["kind"]).to_lowercase();
            private[kind] == reference(object)
        };
        let is_recent = match (claims["iat"].as_i64(), claims["exp"].as_i64()) {
            // Replace tokens after 80 percent of their time.
            (Some(start), Some(end)) => {
                now.unix_timestamp() < start + (end - start) / 5 * 4
                    && grant.lifetime.map(Duration::whole_seconds) == Some(end - start)
            }
            (Some(_), None) => grant.lifetime.is_none(),
            _ => false,
        };
        is_recent
            && common.len() == audiences.len()
            && is_same(grant.account)
            && grant.bound.is_none_or(is_same)
    }
}

/// How claims refer to an object.
fn reference(object: &Value) -> Value {
    json!({"name": object["metadata"]["name"], "uid": object["metadata"]["uid"]})
}

/// Whether an object is still the one that a token was issued for.
fn exists(
    registry: &Registry,
    resource: &'static Resource,
    namespace: &str,
    reference: &Value,
    now: OffsetDateTime,
) -> Result<bool, ApiError> {
    let scope = Scope {
        resource,
        namespace: resource.namespaced.then(|| namespace.to_owned()),
    };
    let object = match registry.get(&scope, text(reference, &["name"])) {
        Ok(object) => object,
        Err(error) if error.code == 404 => return Ok(false),
        Err(error) => return Err(error),
    };
    let deletion = text(&object, &["metadata", "deletionTimestamp"]);
    let is_current = parse_timestamp(deletion).is_none_or(|time| time + LEEWAY > now);
    Ok(is_current && at(&object, &["metadata", "uid"]) == &reference["uid"])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(kind: &str, uid: &str) -> Value {
        json!({"kind": kind, "metadata": {"namespace": "demo", "name": "web", "uid": uid}})
    }

    fn grant<'a>(account: &'a Value, bound: Option<&'a Value>) -> Grant<'a> {
        Grant {
            account,
            bound,
            node: None,
            audiences: Vec::new(),
            lifetime: Some(Duration::hours(1)),
        }
    }

    #[test]
    fn only_unchanged_tokens_are_valid() {
        let issuer = Issuer::random();
        let now = OffsetDateTime::now_utc();
        let account = object("ServiceAccount", "1");
        let audiences = [ISSUER.to_owned()];
        let token = issuer.issue(&grant(&account, None), now).expect("token");
        let (claims, _) = issuer.verify(&token, &audiences, now).expect("claims");
        assert_eq!(claims["sub"], "system:serviceaccount:demo:web");

        for time in [now - Duration::minutes(1), now + Duration::hours(1)] {
            assert!(issuer.verify(&token, &audiences, time).is_none());
        }
        assert!(issuer.verify(&token, &["other".to_owned()], now).is_none());
        assert!(Issuer::random().verify(&token, &audiences, now).is_none());

        let parts: Vec<_> = token.split('.').collect();
        let encode = |part: Value| URL_SAFE_NO_PAD.encode(part.to_string());
        let mut other = claims.clone();
        other["sub"] = "system:serviceaccount:kube-system:admin".into();
        let unsigned = encode(json!({"alg": "none", "kid": issuer.key_id}));
        for forged in [
            format!("{}.{}.{}", parts[0], encode(other), parts[2]),
            format!("{unsigned}.{}.", parts[1]),
            format!("{unsigned}.{}.{}", parts[1], parts[2]),
            format!("{}.{}", parts[0], parts[1]),
            format!("{token}A"),
            String::new(),
            "..".to_owned(),
        ] {
            assert!(
                issuer.verify(&forged, &audiences, now).is_none(),
                "{forged}"
            );
        }
    }

    #[test]
    fn only_tokens_in_secrets_are_valid_forever() {
        let issuer = Issuer::random();
        let now = OffsetDateTime::now_utc();
        let account = object("ServiceAccount", "1");
        let audiences = [ISSUER.to_owned()];
        for (kind, expected) in [("Secret", true), ("Pod", false)] {
            let bound = object(kind, "2");
            let mut grant = grant(&account, Some(&bound));
            grant.lifetime = None;
            let token = issuer.issue(&grant, now).expect("token");
            let later = now + Duration::days(1000);
            assert_eq!(issuer.verify(&token, &audiences, later).is_some(), expected);
        }
    }

    #[test]
    fn tokens_are_replaced_in_time() {
        let issuer = Issuer::random();
        let now = OffsetDateTime::now_utc();
        let (account, pod) = (object("ServiceAccount", "1"), object("Pod", "2"));
        let present = grant(&account, Some(&pod));
        let token = issuer.issue(&present, now).expect("token");
        assert!(issuer.is_fresh(&token, &present, now + Duration::minutes(47)));
        assert!(!issuer.is_fresh(&token, &present, now + Duration::minutes(49)));
        assert!(!issuer.is_fresh("", &present, now));

        let (new_account, new_pod) = (object("ServiceAccount", "3"), object("Pod", "3"));
        assert!(!issuer.is_fresh(&token, &grant(&new_account, Some(&pod)), now));
        assert!(!issuer.is_fresh(&token, &grant(&account, Some(&new_pod)), now));
        let mut other = grant(&account, Some(&pod));
        other.audiences = vec!["vault".to_owned()];
        assert!(!issuer.is_fresh(&token, &other, now));
    }
}
