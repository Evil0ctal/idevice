//! mobileactivationd activates iOS devices.
//! This isn't a normal service, as it requires a new connection for each request.
//! As such, this service requires a provider itself, instead of temporary usage of one.

use plist::Dictionary;

use crate::{Idevice, IdeviceError, IdeviceService, lockdown::LockdownClient, obf};

#[derive(Debug)]
pub struct MobileActivationdClient<'a> {
    provider: Option<&'a dyn crate::provider::IdeviceProvider>,
    /// Pre-connected stream used instead of a fresh service connection.
    /// Only set by [`MobileActivationdClient::from_stream`] (test seam);
    /// consumed by the first command.
    injected: std::sync::Mutex<Option<Idevice>>,
}

/// Internal structure for temporary service connections.
/// This struct exists to take advantage of the service trait.
struct MobileActivationdInternal {
    pub idevice: Idevice,
}

impl IdeviceService for MobileActivationdInternal {
    /// Returns the service name as registered with lockdownd
    fn service_name() -> std::borrow::Cow<'static, str> {
        obf!("com.apple.mobileactivationd")
    }

    async fn from_stream(idevice: Idevice) -> Result<Self, crate::IdeviceError> {
        Ok(Self::new(idevice))
    }

    fn get_socket(&mut self) -> Option<&mut Box<dyn crate::ReadWrite>> {
        self.idevice.socket.as_mut()
    }
}

impl MobileActivationdInternal {
    fn new(idevice: Idevice) -> Self {
        Self { idevice }
    }
}

impl<'a> MobileActivationdClient<'a> {
    pub fn new(provider: &'a dyn crate::provider::IdeviceProvider) -> Self {
        Self {
            provider: Some(provider),
            injected: std::sync::Mutex::new(None),
        }
    }

    /// Builds a client over an already-open stream instead of a provider.
    ///
    /// Intended for framing tests (e.g. `tokio::io::duplex`). The stream is
    /// used for exactly one command, since the real service needs a fresh
    /// connection per request; calls that need a provider (`state` fallback)
    /// return an error on such a client.
    pub fn from_stream(stream: impl crate::ReadWrite + 'static) -> Self {
        let idevice = Idevice::new(Box::new(stream), "mobileactivationd-test");
        Self {
            provider: None,
            injected: std::sync::Mutex::new(Some(idevice)),
        }
    }

    fn provider(&self) -> Result<&'a dyn crate::provider::IdeviceProvider, IdeviceError> {
        self.provider.ok_or_else(|| {
            IdeviceError::UnexpectedResponse("client was built from a stream, no provider".into())
        })
    }

    pub async fn state(&self) -> Result<String, IdeviceError> {
        if let Ok(res) = self.send_command("GetActivationStateRequest", None).await
            && let Some(v) = res.get("Value").and_then(|x| x.as_string())
        {
            Ok(v.to_string())
        } else {
            let provider = self.provider()?;
            let mut lc = LockdownClient::connect(provider).await?;
            lc.start_session(&provider.get_pairing_file().await?)
                .await?;

            let res = lc.get_value(Some("ActivationState"), None).await?;

            lc.shutdown().await?;

            if let Some(v) = res.as_string() {
                Ok(v.to_string())
            } else {
                Err(IdeviceError::UnexpectedResponse(
                    "ActivationState is not a string".into(),
                ))
            }
        }
    }

    pub async fn activated(&self) -> Result<bool, IdeviceError> {
        Ok(self.state().await? == "Activated")
    }

    /// Deactivates the device.
    /// Protocol gives no response on whether it worked or not, so good luck
    pub async fn deactivate(&self) -> Result<(), IdeviceError> {
        self.send_command("DeactivateRequest", None).await?;
        Ok(())
    }

    /// Asks mobileactivationd to build a fresh activation info blob
    /// (`CreateActivationInfoRequest`).
    pub async fn create_activation_info(&self) -> Result<plist::Value, IdeviceError> {
        let res = self
            .send_command("CreateActivationInfoRequest", None)
            .await?;
        Self::extract_value(res)
    }

    pub async fn create_session_info(&self) -> Result<plist::Value, IdeviceError> {
        let res = self
            .send_command("CreateTunnel1SessionInfoRequest", None)
            .await?;
        Self::extract_value(res)
    }

    /// Builds the device-signed activation-info blob for a session
    /// (`CreateTunnel1ActivationInfoRequest`, research doc 07 section 2.4 step 6).
    ///
    /// `handshake` is the albert `HandshakeResponseMessage` bytes. `Options`
    /// (`BasebandWaitCount`) is sent only when `baseband_wait_count` is `Some`;
    /// go-ios uses 90 unconditionally, WiFi-only devices may not need it.
    pub async fn create_tunnel1_activation_info(
        &mut self,
        handshake: &[u8],
        baseband_wait_count: Option<u32>,
    ) -> Result<plist::Value, IdeviceError> {
        let mut req = Dictionary::new();
        req.insert(
            "Command".into(),
            "CreateTunnel1ActivationInfoRequest".into(),
        );
        req.insert("Value".into(), plist::Value::Data(handshake.to_vec()));
        if let Some(n) = baseband_wait_count {
            let mut opts = Dictionary::new();
            opts.insert("BasebandWaitCount".into(), plist::Value::Integer(n.into()));
            req.insert("Options".into(), plist::Value::Dictionary(opts));
        }
        let res = self.send_request(req).await?;
        Self::extract_value(res)
    }

    /// Hands the albert activation record back to the device
    /// (`HandleActivationInfoWithSessionRequest`, research doc 07 section 2.4 step 10).
    ///
    /// `record_xml` is the raw serialized XML of the activation record. It is
    /// wrapped as a `plist::Value::Data` node and deliberately NOT re-parsed
    /// (mirrors libimobiledevice's `plist_data_from_plist`).
    /// `response_headers` are the flattened HTTP response headers from the
    /// deviceActivation POST (required on iOS 11.2+).
    pub async fn handle_activation_info_with_session(
        &mut self,
        record_xml: &[u8],
        response_headers: Dictionary,
    ) -> Result<(), IdeviceError> {
        let mut req = Dictionary::new();
        req.insert(
            "Command".into(),
            "HandleActivationInfoWithSessionRequest".into(),
        );
        req.insert("Value".into(), plist::Value::Data(record_xml.to_vec()));
        req.insert(
            "ActivationResponseHeaders".into(),
            plist::Value::Dictionary(response_headers),
        );
        let res = self.send_request(req).await?;
        if let Some(err) = res.get("Error") {
            return Err(IdeviceError::UnexpectedResponse(format!(
                "mobileactivationd returned error: {err:?}"
            )));
        }
        Ok(())
    }

    fn extract_value(res: Dictionary) -> Result<plist::Value, IdeviceError> {
        if let Some(err) = res.get("Error") {
            return Err(IdeviceError::UnexpectedResponse(format!(
                "mobileactivationd returned error: {err:?}"
            )));
        }
        res.get("Value")
            .cloned()
            .ok_or_else(|| IdeviceError::UnexpectedResponse("response missing Value".into()))
    }

    async fn send_command(
        &self,
        command: impl Into<String>,
        value: Option<&str>,
    ) -> Result<Dictionary, IdeviceError> {
        let mut service = self.service_connect().await?;
        let command = command.into();
        let req = crate::plist!({
            "Command": command,
            "Value":? value,
        });
        service.send_plist(req).await?;
        service.read_plist().await
    }

    /// Sends a fully-built request dictionary on a fresh service connection.
    async fn send_request(&self, req: Dictionary) -> Result<Dictionary, IdeviceError> {
        let mut service = self.service_connect().await?;
        service.send_plist(plist::Value::Dictionary(req)).await?;
        service.read_plist().await
    }

    async fn service_connect(&self) -> Result<Idevice, IdeviceError> {
        if let Some(injected) = self
            .injected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            return Ok(injected);
        }
        Ok(MobileActivationdInternal::connect(self.provider()?)
            .await?
            .idevice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// Fake device end: reads one length-prefixed plist request, replies with
    /// `reply`, and returns the request it saw.
    async fn serve_one(mut dev: DuplexStream, reply: plist::Dictionary) -> plist::Dictionary {
        let mut len = [0u8; 4];
        dev.read_exact(&mut len).await.unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
        dev.read_exact(&mut body).await.unwrap();
        let req: plist::Dictionary = plist::from_bytes(&body).unwrap();

        let mut out = Vec::new();
        plist::to_writer_xml(&mut out, &plist::Value::Dictionary(reply)).unwrap();
        dev.write_all(&(out.len() as u32).to_be_bytes())
            .await
            .unwrap();
        dev.write_all(&out).await.unwrap();
        req
    }

    fn value_reply() -> plist::Dictionary {
        let mut d = plist::Dictionary::new();
        d.insert("Value".into(), plist::Value::String("ok".into()));
        d
    }

    #[tokio::test]
    async fn create_tunnel1_omits_options_when_none() {
        let (host, dev) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(serve_one(dev, value_reply()));
        let mut client = MobileActivationdClient::from_stream(host);

        client
            .create_tunnel1_activation_info(b"hs", None)
            .await
            .unwrap();

        let req = server.await.unwrap();
        assert_eq!(
            req.get("Command").and_then(|v| v.as_string()),
            Some("CreateTunnel1ActivationInfoRequest")
        );
        assert_eq!(req.get("Value").and_then(|v| v.as_data()), Some(&b"hs"[..]));
        assert!(req.get("Options").is_none());
    }

    #[tokio::test]
    async fn create_tunnel1_sets_baseband_90_when_some() {
        let (host, dev) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(serve_one(dev, value_reply()));
        let mut client = MobileActivationdClient::from_stream(host);

        client
            .create_tunnel1_activation_info(b"hs", Some(90))
            .await
            .unwrap();

        let req = server.await.unwrap();
        let opts = req.get("Options").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(
            opts.get("BasebandWaitCount")
                .and_then(|v| v.as_unsigned_integer()),
            Some(90)
        );
    }

    #[tokio::test]
    async fn handle_activation_info_wraps_record_as_data_and_sends_headers() {
        let (host, dev) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(serve_one(dev, plist::Dictionary::new()));
        let mut client = MobileActivationdClient::from_stream(host);

        let record = b"<?xml version=\"1.0\"?><plist><dict/></plist>";
        let mut headers = plist::Dictionary::new();
        headers.insert("X-Apple-Foo".into(), plist::Value::String("bar".into()));

        client
            .handle_activation_info_with_session(record, headers)
            .await
            .unwrap();

        let req = server.await.unwrap();
        assert_eq!(
            req.get("Command").and_then(|v| v.as_string()),
            Some("HandleActivationInfoWithSessionRequest")
        );
        assert_eq!(
            req.get("Value").and_then(|v| v.as_data()),
            Some(&record[..])
        );
        let h = req
            .get("ActivationResponseHeaders")
            .and_then(|v| v.as_dictionary())
            .unwrap();
        assert_eq!(
            h.get("X-Apple-Foo").and_then(|v| v.as_string()),
            Some("bar")
        );
    }
}
