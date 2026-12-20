use crate::*;
use makepad_web_runtime::ForkReceipt;

impl<H: BrowserHost> AgentEngine<H> {
    /// Forks committed host storage only. No tab, live JS or grant crosses this boundary.
    pub fn fork_context(&self, source: &AgentSessionId, options: ForkOptions)
        -> Result<(AgentSessionId, ForkReceipt), Error>
    {
        let id = source.context_id();
        self.authorize(source, id)?;
        let receipt = self.host.fork_context(id, options)?;
        let child = self.bind(receipt.fork_context_id, source.0.policy.clone(), source.0.viewport)?;
        Ok((child, receipt))
    }
}
