use super::H3Connection;
use crate::quic::{Connection, Result};
impl H3Connection {
    /// Map an ordinary browser request to pseudo-headers with the same
    /// hop-by-hop filtering, Latin-1 values and limits as the HTTP/2 path.
    pub fn send_request(&mut self, c: &mut Connection, req: &crate::RawHttpRequest) -> Result<u64> {
        crate::http::validate_request(req, &crate::http::request_limits(&self.limits))
            .map_err(std::io::Error::other)?;
        let limit = self
            .peer_settings
            .as_ref()
            .and_then(|s| s.get(&6))
            .and_then(|n| usize::try_from(*n).ok())
            .unwrap_or(usize::MAX);
        let fields = crate::h2::request_fields(req, &self.limits, limit)
            .map_err(std::io::Error::other)?
            .into_iter()
            .map(|(k, v)| {
                (
                    String::from_utf8(k).expect("validated ASCII field name"),
                    v.into_iter().map(char::from).collect(),
                )
            })
            .collect();
        let id = self.request(c, &fields, req.body.is_empty())?;
        if !req.body.is_empty() {
            self.data(c, id, &req.body, true)?;
        }
        Ok(id)
    }
    pub fn send_response(&mut self, c: &mut Connection, id: u64, res: &crate::RawHttpResponse) -> Result<()> {
        self.respond(c, id, res.status, &res.headers, res.body.is_empty())?;
        if !res.body.is_empty() {
            self.data(c, id, &res.body, true)?;
        }
        Ok(())
    }
}
