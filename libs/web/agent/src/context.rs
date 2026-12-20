use crate::*;
use makepad_web_runtime::{ContextDestroyReport, ContextSpec, RendererInitConfig, StorageNamespace, TabSpec};

#[derive(Clone, Debug)]
pub struct AgentContextSpec {
    /// None selects a fresh ephemeral namespace for this call, including when
    /// the same spec is reused by multiple workers.
    pub persistent_profile: Option<StorageNamespace>,
    pub private: bool,
    pub egress_policy: EgressPolicy,
    pub viewport: wt::Size,
    pub deterministic_clock: bool,
    pub init: RendererInitConfig,
}

impl Default for AgentContextSpec {
    fn default() -> Self {
        Self {
            persistent_profile: None, private: false, egress_policy: Default::default(),
            viewport: wt::Size::new(1024., 768.), deterministic_clock: false,
            init: RendererInitConfig { enable_js: true, ..Default::default() },
        }
    }
}

impl<H: BrowserHost> AgentEngine<H> {
    pub fn create_context(&self, spec: AgentContextSpec) -> Result<AgentSessionId, Error> {
        let AgentContextSpec { persistent_profile, private, egress_policy, viewport, deterministic_clock, mut init } = spec;
        if ![viewport.width, viewport.height].into_iter().all(|n| n.is_finite() && n >= 1.) {
            return Err(Error::Invalid("invalid viewport"));
        }
        init.deterministic_clock = deterministic_clock;
        if matches!(persistent_profile, Some(StorageNamespace::Transient(_))) {
            return Err(Error::Invalid("ephemeral contexts allocate their own namespace"));
        }
        let id = self.host.create_context(ContextSpec {
            namespace: persistent_profile.unwrap_or_else(StorageNamespace::transient),
            incognito: private, init, allow_file_urls: false, allow_local_network: false, label: None,
        })?;
        self.bind(id, egress_policy, viewport)
    }

    pub fn destroy_context(&self, session: &AgentSessionId) -> Result<ContextDestroyReport, Error> {
        let id = session.context_id();
        self.authorize(session, id)?;
        let report = self.host.destroy_context(id)?;
        session.0.wake.notify();
        if !report.is_clean() { return Err(Error::Teardown(report)); }
        Ok(report)
    }

    fn tab_spec(&self, session: &AgentSessionId, url: &str) -> Result<TabSpec, Error> {
        self.authorize(session, session.context_id())?;
        session.0.policy.check(url)?;
        Ok(TabSpec { initial_url: url.into(), viewport: session.0.viewport, dpi: 1., dark: false, visible: true })
    }

    fn placed(&self, session: &AgentSessionId, tab: TabId) -> Result<TargetAddress, Error> {
        let result = self.root(session, tab);
        if result.is_err() { self.host.close_tab(session.context_id(), tab)?; }
        result
    }

    pub fn open_tab(&self, session: &AgentSessionId, url: &str) -> Result<TargetAddress, Error> {
        let spec = self.tab_spec(session, url)?;
        let tab = self.host.create_tab(session.context_id(), spec)?;
        self.placed(session, tab)
    }
}

impl<const I: bool> AgentEngine<BrowserContext<I>> {
    /// Use a configured browser (including its process launcher and broker),
    /// or create a fresh one with the selected isolation mode.
    pub fn with_browser_context(host: Option<BrowserContext<I>>) -> Self {
        Self::new(host.unwrap_or_default())
    }

    /// Read the target document's clock in milliseconds.
    pub fn page_time(&self, t: &TargetAddress) -> Result<f64, Error> {
        self.validate(t)?;
        let now = self.host.page_clock(t.context_id, t.tab_id, t.frame_id, t.doc_incarnation, None)?;
        self.validate(t)?;
        Ok(now)
    }

    /// Step one deterministic document's clock and process its due timers and frame callbacks.
    pub fn advance_time(&self, t: &TargetAddress, delta: std::time::Duration) -> Result<f64, Error> {
        let _guard = self.begin(t)?;
        self.validate(t)?;
        let now = self.host.page_clock(t.context_id, t.tab_id, t.frame_id, t.doc_incarnation, Some(delta))?;
        self.validate(t)?;
        Ok(now)
    }

    /// Trusted embedding input. This is intentionally absent from the tool manifest.
    pub fn open_html(&self, session: &AgentSessionId, url: &str, html: String) -> Result<TargetAddress, Error> {
        let spec = self.tab_spec(session, url)?;
        let tab = self.host.open_html(session.context_id(), spec, html, 0, 0)?;
        self.placed(session, tab)
    }
}

/// A host with an isolated script query must bind execution to the issued
/// world. A page-realm eval is never a substitute.
pub trait IsolatedEvaluator: BrowserHost {
    fn eval_in_world(&self, target: &TargetAddress, world: makepad_web_runtime::IsolatedWorldId, js: &str)
        -> Result<String, HostError>;
}

impl<const I: bool> IsolatedEvaluator for BrowserContext<I> {
    fn eval_in_world(&self, t: &TargetAddress, world: makepad_web_runtime::IsolatedWorldId, js: &str)
        -> Result<String, HostError>
    {
        self.eval_in_world(t.context_id, t.tab_id, t.frame_id, t.doc_incarnation, world, js)
    }
}

impl<H: IsolatedEvaluator> AgentEngine<H> {
    pub fn eval_isolated(&self, t: &TargetAddress, spec: IsolatedWorldSpec, js: &str)
        -> Result<Tainted<String>, Error>
    {
        let _guard = self.begin(t)?;
        self.validate(t)?;
        if spec.allow_network || spec.allow_dom_mutation { return Err(Error::Denied); }
        let world = self.host.create_isolated_world(t.context_id, t.tab_id, t.frame_id, spec)?;
        let result = self.validate(t).and_then(|_| Ok(self.host.eval_in_world(t, world, js)?));
        self.host.destroy_isolated_world(t.context_id, world)?;
        self.validate(t)?;
        Ok(Tainted::text(&result?))
    }
}
