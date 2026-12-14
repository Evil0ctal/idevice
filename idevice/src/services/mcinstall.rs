//! MCInstall (`com.apple.mobile.MCInstall`) configuration-profile client.
//!
//! Wire format: `[u32 big-endian length][plist]`. Requests are sent as XML
//! plists; replies carry `Status == "Acknowledged"` on success or an
//! `ErrorChain` on failure. Reached over classic lockdown, not RSD.
//! See `docs/07-research-phase5-provisioning.md §C` in the outer repository.

use plist::{Dictionary, Value};

use crate::{Idevice, IdeviceError, IdeviceService, obf};

/// Upper bound on an inbound frame.
pub(crate) const MAX_MESSAGE_LEN: usize = 8 * 1024 * 1024;

/// One entry from `GetProfileList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledProfile {
    pub identifier: String,
    pub uuid: Option<String>,
    pub payload_type: Option<String>,
}

#[derive(Debug)]
pub struct MCInstallClient {
    pub idevice: Idevice,
}

/// Serializes a request as `[u32 BE length][XML plist]`.
pub(crate) fn encode(req: &Dictionary) -> Result<Vec<u8>, IdeviceError> {
    let mut body = Vec::new();
    plist::to_writer_xml(&mut body, req)?;
    let len = u32::try_from(body.len()).map_err(|_| IdeviceError::IntegerOverflow)?;
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&body);
    Ok(framed)
}

/// Reads one length-prefixed plist reply, rejecting frames over 8 MiB.
pub(crate) async fn read_message(idevice: &mut Idevice) -> Result<Dictionary, IdeviceError> {
    let len_bytes = idevice.read_raw(4).await?;
    let len = u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
    if len > MAX_MESSAGE_LEN {
        return Err(IdeviceError::UnexpectedResponse(format!(
            "MCInstall reply of {len} bytes exceeds {MAX_MESSAGE_LEN} byte cap"
        )));
    }
    let body = idevice.read_raw(len).await?;
    Ok(plist::from_bytes(&body)?)
}

/// Succeeds on `Status == "Acknowledged"`; otherwise surfaces `ErrorChain`.
pub(crate) fn check_status(reply: &Dictionary) -> Result<(), IdeviceError> {
    match reply.get("Status").and_then(Value::as_string) {
        Some("Acknowledged") => Ok(()),
        status => {
            let chain = reply
                .get("ErrorChain")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(describe_error)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .filter(|s| !s.is_empty());
            Err(IdeviceError::UnexpectedResponse(match chain {
                Some(c) => format!("MCInstall error: {c}"),
                None => format!("MCInstall status {}", status.unwrap_or("<missing>")),
            }))
        }
    }
}

fn describe_error(item: &Value) -> String {
    let Some(d) = item.as_dictionary() else {
        return "<non-dictionary error>".to_string();
    };
    let desc = d
        .get("LocalizedDescription")
        .and_then(Value::as_string)
        .unwrap_or("<no description>");
    let domain = d.get("ErrorDomain").and_then(Value::as_string);
    let code = d.get("ErrorCode").and_then(Value::as_signed_integer);
    match (domain, code) {
        (Some(dom), Some(c)) => format!("{desc} ({dom} {c})"),
        (None, Some(c)) => format!("{desc} ({c})"),
        (Some(dom), None) => format!("{desc} ({dom})"),
        (None, None) => desc.to_string(),
    }
}

fn request(request_type: &str) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("RequestType".into(), request_type.into());
    d
}

fn parse_profile_list(reply: &Dictionary) -> Result<Vec<InstalledProfile>, IdeviceError> {
    let malformed =
        |what: &str| IdeviceError::UnexpectedResponse(format!("GetProfileList: malformed {what}"));
    let metadata = match reply.get("ProfileMetadata") {
        None => None,
        Some(v) => Some(
            v.as_dictionary()
                .ok_or_else(|| malformed("ProfileMetadata"))?,
        ),
    };
    let mut ids: Vec<String> = Vec::new();
    if let Some(v) = reply.get("OrderedIdentifiers") {
        for item in v
            .as_array()
            .ok_or_else(|| malformed("OrderedIdentifiers"))?
        {
            let id = item
                .as_string()
                .ok_or_else(|| malformed("OrderedIdentifiers entry"))?;
            if !ids.iter().any(|i| i == id) {
                ids.push(id.to_string());
            }
        }
    }
    if let Some(m) = metadata {
        for key in m.keys() {
            if !ids.iter().any(|i| i == key) {
                ids.push(key.clone());
            }
        }
    }
    Ok(ids
        .into_iter()
        .map(|id| {
            let entry = metadata
                .and_then(|m| m.get(&id))
                .and_then(Value::as_dictionary);
            let field = |k: &str| {
                entry
                    .and_then(|e| e.get(k))
                    .and_then(Value::as_string)
                    .map(str::to_string)
            };
            InstalledProfile {
                uuid: field("PayloadUUID"),
                payload_type: field("PayloadType"),
                identifier: id,
            }
        })
        .collect())
}

impl IdeviceService for MCInstallClient {
    fn service_name() -> std::borrow::Cow<'static, str> {
        obf!("com.apple.mobile.MCInstall")
    }

    async fn from_stream(idevice: Idevice) -> Result<Self, IdeviceError> {
        Ok(Self::new(idevice))
    }

    fn get_socket(&mut self) -> Option<&mut Box<dyn crate::ReadWrite>> {
        self.idevice.socket.as_mut()
    }
}

impl MCInstallClient {
    /// Wraps an already-connected service connection. Use
    /// [`IdeviceService::connect`] to open one over classic lockdown.
    pub fn new(idevice: Idevice) -> Self {
        Self { idevice }
    }

    /// Builds a client over an arbitrary stream (test seam, e.g. `tokio::io::duplex`).
    pub fn from_test_stream(stream: impl crate::ReadWrite + 'static) -> Self {
        Self::new(Idevice::new(Box::new(stream), "mcinstall-test"))
    }

    async fn send(&mut self, req: &Dictionary) -> Result<(), IdeviceError> {
        let framed = encode(req)?;
        self.idevice.send_raw(&framed).await
    }

    /// Sends a request and returns the reply after checking its status.
    async fn call(&mut self, req: Dictionary) -> Result<Dictionary, IdeviceError> {
        self.send(&req).await?;
        let reply = read_message(&mut self.idevice).await?;
        check_status(&reply)?;
        Ok(reply)
    }

    pub async fn hello_host(&mut self) -> Result<(), IdeviceError> {
        self.call(request("HelloHostIdentifier")).await.map(|_| ())
    }

    pub async fn flush_config(&mut self) -> Result<(), IdeviceError> {
        self.call(request("Flush")).await.map(|_| ())
    }

    pub async fn get_cloud_configuration(&mut self) -> Result<Dictionary, IdeviceError> {
        let reply = self.call(request("GetCloudConfiguration")).await?;
        Ok(reply
            .get("CloudConfiguration")
            .and_then(Value::as_dictionary)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn set_cloud_configuration(
        &mut self,
        config: Dictionary,
    ) -> Result<(), IdeviceError> {
        let mut req = request("SetCloudConfiguration");
        req.insert("CloudConfiguration".into(), Value::Dictionary(config));
        self.call(req).await.map(|_| ())
    }

    pub async fn add_profile(&mut self, profile: &[u8]) -> Result<(), IdeviceError> {
        let mut req = request("InstallProfile");
        req.insert("Payload".into(), Value::Data(profile.to_vec()));
        self.call(req).await.map(|_| ())
    }

    /// Lists installed profiles: `OrderedIdentifiers` first (device order), then
    /// any `ProfileMetadata` keys not already listed. Fails closed: a present
    /// but malformed `OrderedIdentifiers`/`ProfileMetadata` (or a non-string
    /// identifier) is an error, never an empty list, because callers use this
    /// to refuse MDM-enrolled devices. `uuid`/`payload_type` are `None` when
    /// absent from the metadata entry.
    pub async fn get_profile_list(&mut self) -> Result<Vec<InstalledProfile>, IdeviceError> {
        let reply = self.call(request("GetProfileList")).await?;
        parse_profile_list(&reply)
    }

    pub async fn remove_profile(&mut self, identifier: &str) -> Result<(), IdeviceError> {
        let mut req = request("RemoveProfile");
        req.insert("ProfileIdentifier".into(), identifier.into());
        self.call(req).await.map(|_| ())
    }

    /// True when the device's cloud configuration reports `IsSupervised`.
    pub async fn is_supervised(&mut self) -> Result<bool, IdeviceError> {
        let cfg = self.get_cloud_configuration().await?;
        Ok(cfg
            .get("IsSupervised")
            .and_then(Value::as_boolean)
            .unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    fn dict(entries: Vec<(&str, Value)>) -> Dictionary {
        let mut d = Dictionary::new();
        for (k, v) in entries {
            d.insert(k.into(), v);
        }
        d
    }

    fn ack() -> Dictionary {
        dict(vec![("Status", "Acknowledged".into())])
    }

    async fn script_reply(server: &mut DuplexStream, reply: &Dictionary) {
        server.write_all(&encode(reply).unwrap()).await.unwrap();
    }

    async fn read_request(server: &mut DuplexStream) -> (u32, Dictionary) {
        let mut len = [0u8; 4];
        server.read_exact(&mut len).await.unwrap();
        let n = u32::from_be_bytes(len);
        let mut body = vec![0u8; n as usize];
        server.read_exact(&mut body).await.unwrap();
        (n, plist::from_bytes(&body).unwrap())
    }

    #[tokio::test]
    async fn install_profile_frames_payload_be_length() {
        let (client_end, mut server) = tokio::io::duplex(64 * 1024);
        script_reply(&mut server, &ack()).await;
        let mut client = MCInstallClient::from_test_stream(client_end);
        client.add_profile(&[1, 2, 3, 4]).await.unwrap();
        let (n, req) = read_request(&mut server).await;
        assert!(n > 0);
        assert_eq!(
            req.get("RequestType").and_then(|v| v.as_string()),
            Some("InstallProfile")
        );
        assert_eq!(
            req.get("Payload").and_then(|v| v.as_data()),
            Some(&[1u8, 2, 3, 4][..])
        );
    }

    #[tokio::test]
    async fn set_cloud_configuration_wraps_dict() {
        let (client_end, mut server) = tokio::io::duplex(64 * 1024);
        script_reply(&mut server, &ack()).await;
        let mut client = MCInstallClient::from_test_stream(client_end);
        let cfg = dict(vec![("IsSupervised", true.into())]);
        client.set_cloud_configuration(cfg.clone()).await.unwrap();
        let (_, req) = read_request(&mut server).await;
        assert_eq!(
            req.get("RequestType").and_then(|v| v.as_string()),
            Some("SetCloudConfiguration")
        );
        assert_eq!(
            req.get("CloudConfiguration")
                .and_then(|v| v.as_dictionary()),
            Some(&cfg)
        );
    }

    #[test]
    fn parse_status_acknowledged() {
        assert!(check_status(&ack()).is_ok());
    }

    #[test]
    fn parse_status_error_extracts_errorchain() {
        let chain = Value::Array(vec![Value::Dictionary(dict(vec![
            ("ErrorCode", 4001.into()),
            ("LocalizedDescription", "Profile install failed".into()),
        ]))]);
        let reply = dict(vec![("Status", "Error".into()), ("ErrorChain", chain)]);
        let err = check_status(&reply).unwrap_err().to_string();
        assert!(err.contains("Profile install failed"), "{err}");
        assert!(err.contains("4001"), "{err}");
    }

    #[tokio::test]
    async fn get_profile_list_parses_ordered_identifiers_and_metadata() {
        let (client_end, mut server) = tokio::io::duplex(64 * 1024);
        let meta = dict(vec![
            (
                "com.a",
                Value::Dictionary(dict(vec![
                    ("PayloadUUID", "UUID-A".into()),
                    ("PayloadType", "Configuration".into()),
                ])),
            ),
            ("com.b", Value::Dictionary(dict(vec![]))),
        ]);
        let reply = dict(vec![
            ("Status", "Acknowledged".into()),
            (
                "OrderedIdentifiers",
                Value::Array(vec!["com.b".into(), "com.a".into()]),
            ),
            ("ProfileMetadata", Value::Dictionary(meta)),
        ]);
        script_reply(&mut server, &reply).await;
        let mut client = MCInstallClient::from_test_stream(client_end);
        let list = client.get_profile_list().await.unwrap();
        assert_eq!(
            list,
            vec![
                InstalledProfile {
                    identifier: "com.b".into(),
                    uuid: None,
                    payload_type: None
                },
                InstalledProfile {
                    identifier: "com.a".into(),
                    uuid: Some("UUID-A".into()),
                    payload_type: Some("Configuration".into())
                },
            ]
        );
    }

    #[tokio::test]
    async fn get_profile_list_falls_back_to_metadata_when_ordered_absent() {
        let (client_end, mut server) = tokio::io::duplex(64 * 1024);
        let meta = dict(vec![(
            "com.mdm",
            Value::Dictionary(dict(vec![("PayloadUUID", "UUID-M".into())])),
        )]);
        let reply = dict(vec![
            ("Status", "Acknowledged".into()),
            ("ProfileMetadata", Value::Dictionary(meta)),
        ]);
        script_reply(&mut server, &reply).await;
        let mut client = MCInstallClient::from_test_stream(client_end);
        let list = client.get_profile_list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].identifier, "com.mdm");
        assert_eq!(list[0].uuid.as_deref(), Some("UUID-M"));
    }

    #[tokio::test]
    async fn get_profile_list_appends_unlisted_metadata_keys() {
        let (client_end, mut server) = tokio::io::duplex(64 * 1024);
        let meta = dict(vec![
            ("com.a", Value::Dictionary(dict(vec![]))),
            ("com.extra", Value::Dictionary(dict(vec![]))),
        ]);
        let reply = dict(vec![
            ("Status", "Acknowledged".into()),
            ("OrderedIdentifiers", Value::Array(vec!["com.a".into()])),
            ("ProfileMetadata", Value::Dictionary(meta)),
        ]);
        script_reply(&mut server, &reply).await;
        let mut client = MCInstallClient::from_test_stream(client_end);
        let ids: Vec<_> = client
            .get_profile_list()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.identifier)
            .collect();
        assert_eq!(ids, vec!["com.a", "com.extra"]);
    }

    #[tokio::test]
    async fn get_profile_list_errors_when_ordered_not_array() {
        let (client_end, mut server) = tokio::io::duplex(64 * 1024);
        let reply = dict(vec![
            ("Status", "Acknowledged".into()),
            ("OrderedIdentifiers", "oops".into()),
        ]);
        script_reply(&mut server, &reply).await;
        let mut client = MCInstallClient::from_test_stream(client_end);
        assert!(client.get_profile_list().await.is_err());
    }

    #[tokio::test]
    async fn read_message_rejects_frame_over_8mib() {
        let (client_end, mut server) = tokio::io::duplex(64 * 1024);
        let too_big = (MAX_MESSAGE_LEN as u32 + 1).to_be_bytes();
        server.write_all(&too_big).await.unwrap();
        let mut idevice = Idevice::new(Box::new(client_end), "cap-test");
        let err = read_message(&mut idevice).await.unwrap_err().to_string();
        assert!(err.contains("exceeds"), "{err}");
    }
}
