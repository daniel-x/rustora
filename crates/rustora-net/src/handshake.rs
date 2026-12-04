// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The connection handshake (`OpenRA.Game/Network/Handshake.cs`).

use rustora_core::fieldloader::load;
use rustora_core::miniyaml::{MiniYaml, MiniYamlNode, nodes_to_string};
use rustora_derive::FieldLoad;

use crate::NetError;
use crate::session::Client;

/// `ProtocolVersion.Handshake`, the first value a server sends on a new connection.
pub const HANDSHAKE_PROTOCOL: i32 = 7;
/// `ProtocolVersion.Orders`.
pub const ORDERS_PROTOCOL: i32 = 21;

fn invalid(e: impl std::fmt::Display) -> NetError {
    NetError::Invalid(format!("invalid handshake: {e}"))
}

fn field(key: &str, value: &Option<String>) -> MiniYamlNode {
    MiniYamlNode::with_value_str(key, value.clone().unwrap_or_default())
}

#[derive(Clone, Debug, Default, FieldLoad)]
pub struct HandshakeRequest {
    #[field(name = "Mod")]
    pub mod_id: Option<String>,
    pub version: Option<String>,
    pub auth_token: Option<String>,
    /// rustora: the UDP port of the WebTransport protocol (`crate::webtransport`), 0 if the server has none. OpenRA
    /// clients and older rustora clients ignore the WebTransport fields.
    pub web_transport_port: i32,
    /// rustora: the version of the compact protocol (`crate::compact::PROTOCOL_VERSION`).
    pub web_transport_protocol: i32,
    /// rustora: the hex SHA-256 hash of the server's self-signed certificate; empty for a certificate that a
    /// certificate authority signed.
    pub web_transport_certificate_hash: Option<String>,
}

impl HandshakeRequest {
    pub fn serialize(&self) -> String {
        let mut fields = vec![
            field("Mod", &self.mod_id),
            field("Version", &self.version),
            field("AuthToken", &self.auth_token),
        ];
        if self.web_transport_port != 0 {
            fields.push(MiniYamlNode::with_value_str(
                "WebTransportPort",
                self.web_transport_port.to_string(),
            ));
            fields.push(MiniYamlNode::with_value_str(
                "WebTransportProtocol",
                self.web_transport_protocol.to_string(),
            ));
            fields.push(field("WebTransportCertificateHash", &self.web_transport_certificate_hash));
        }
        nodes_to_string(&[MiniYamlNode::new("Handshake", MiniYaml::new(None, fields))])
    }

    pub fn deserialize(data: &str, name: &str) -> Result<HandshakeRequest, NetError> {
        let nodes = MiniYaml::from_str(data, name, true).map_err(invalid)?;
        let first = nodes.first().ok_or_else(|| invalid("empty"))?;
        load(&first.value).map_err(invalid)
    }
}

#[derive(Clone, Debug, FieldLoad)]
pub struct HandshakeResponse {
    #[field(name = "Mod")]
    pub mod_id: Option<String>,
    pub version: Option<String>,
    pub password: Option<String>,
    pub orders_protocol: i32,
    pub fingerprint: Option<String>,
    pub auth_signature: Option<String>,
    /// rustora: the comma separated extensions of the compact protocol that a client on a WebTransport session
    /// supports, such as [`crate::compact::EXTENSION_PINGS`]. Servers that do not know the field ignore it.
    pub web_transport_extensions: Option<String>,
    #[field(ignore)]
    pub client: Client,
}

impl Default for HandshakeResponse {
    /// `OrdersProtocol` defaults to 7 so that servers detect clients from before the field existed.
    fn default() -> Self {
        HandshakeResponse {
            mod_id: None,
            version: None,
            password: None,
            orders_protocol: HANDSHAKE_PROTOCOL,
            fingerprint: None,
            auth_signature: None,
            web_transport_extensions: None,
            client: Client::default(),
        }
    }
}

impl HandshakeResponse {
    pub fn serialize(&self) -> String {
        let mut fields = vec![
            field("Mod", &self.mod_id),
            field("Version", &self.version),
            field("Password", &self.password),
            field("Fingerprint", &self.fingerprint),
            field("AuthSignature", &self.auth_signature),
            MiniYamlNode::with_value_str("OrdersProtocol", self.orders_protocol.to_string()),
        ];
        if self.web_transport_extensions.is_some() {
            fields.push(field("WebTransportExtensions", &self.web_transport_extensions));
        }
        nodes_to_string(&[
            MiniYamlNode::new("Handshake", MiniYaml::new(None, fields)),
            MiniYamlNode::new("Client", self.client.serialize().value),
        ])
    }

    /// Whether the client listed `extension` in `WebTransportExtensions`.
    pub fn has_web_transport_extension(&self, extension: &str) -> bool {
        self.web_transport_extensions
            .as_deref()
            .is_some_and(|list| list.split(',').any(|e| e.trim() == extension))
    }

    pub fn deserialize(data: &str, name: &str) -> Result<HandshakeResponse, NetError> {
        let mut handshake = HandshakeResponse::default();
        for n in MiniYaml::from_str(data, name, true).map_err(invalid)? {
            match n.key.as_str() {
                "Handshake" => {
                    let client = std::mem::take(&mut handshake.client);
                    handshake = load(&n.value).map_err(invalid)?;
                    handshake.client = client;
                }
                "Client" => handshake.client = load(&n.value).map_err(invalid)?,
                _ => {}
            }
        }
        Ok(handshake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_round_trip() {
        let r = HandshakeResponse {
            mod_id: Some("ra".into()),
            version: Some("release-20250330".into()),
            orders_protocol: ORDERS_PROTOCOL,
            client: Client {
                name: Some("Commander".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let back = HandshakeResponse::deserialize(&r.serialize(), "test").unwrap();
        assert_eq!(back.mod_id.as_deref(), Some("ra"));
        assert_eq!(back.orders_protocol, ORDERS_PROTOCOL);
        assert_eq!(back.client.name.as_deref(), Some("Commander"));
    }

    #[test]
    fn request_carries_the_web_transport_fields_only_when_offered() {
        let plain = HandshakeRequest {
            mod_id: Some("ra".into()),
            auth_token: Some("token".into()),
            ..Default::default()
        };
        assert!(!plain.serialize().contains("WebTransport"));
        let offered = HandshakeRequest {
            web_transport_port: 1234,
            web_transport_protocol: 1,
            web_transport_certificate_hash: Some("ab".repeat(32)),
            ..plain
        };
        let back = HandshakeRequest::deserialize(&offered.serialize(), "test").unwrap();
        assert_eq!(back.auth_token.as_deref(), Some("token"));
        assert_eq!(back.web_transport_port, 1234);
        assert_eq!(back.web_transport_protocol, 1);
        assert_eq!(back.web_transport_certificate_hash, offered.web_transport_certificate_hash);
        let old = HandshakeRequest::deserialize("Handshake:\n\tMod: ra\n\tFutureField: 1\n", "test").unwrap();
        assert_eq!(old.web_transport_port, 0);
    }

    #[test]
    fn response_carries_the_extensions_only_when_set() {
        let plain = HandshakeResponse::default();
        assert!(!plain.serialize().contains("WebTransport"));
        let back = HandshakeResponse::deserialize(&plain.serialize(), "test").unwrap();
        assert!(!back.has_web_transport_extension("Pings"));
        let with = HandshakeResponse {
            web_transport_extensions: Some("Future, Pings".into()),
            ..Default::default()
        };
        let back = HandshakeResponse::deserialize(&with.serialize(), "test").unwrap();
        assert!(back.has_web_transport_extension("Pings"));
        assert!(back.has_web_transport_extension("Future"));
        assert!(!back.has_web_transport_extension("Ping"));
    }

    #[test]
    fn missing_protocol_is_old_client() {
        let back = HandshakeResponse::deserialize("Handshake:\n\tMod: ra\n", "test").unwrap();
        assert_eq!(back.orders_protocol, HANDSHAKE_PROTOCOL);
    }
}
