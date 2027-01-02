#![forbid(unsafe_code)]
//! Tags are append-only within a version. Changing a tag or its meaning
//! requires a new SITE_WIRE_VERSION.
use super::*;
use crate::{devtools_inspect::STYLE_PROPERTIES, history::HistoryUpdate, session::{Intent, Pending, Restore}, *};
use makepad_web_css::{HotSelectorStat, MatchedDecl, MatchedRuleInfo, RuleOriginKind};
use makepad_web_layout::{StickyClamp, StickyInsets};
use makepad_web_net::{HttpProtocol, NetTiming, ReferrerPolicy};
use makepad_web_paint::{NestedScrollRect, ScrollShiftPlan, StickyTransformSlot};
use wt::{AiActionGrant, AiGrantScope, AiGrantTarget, EdgeSizes, Point, Rect, Size, WebA11yWindow};

impl Wire for Url {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { put_str(&self.as_str(), out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Url::parse(string(input)?).map_err(|_| invalid("URL")) }
}

// These reply fields refer to fixed names in the engine. Resolve them without interning input.
impl Wire for &'static str {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { put_str(self, out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let name = string(input)?;
        const NAMES: &[&str] = &["block", "flex", "grid", "inline", "table", "replaced", "loading", "interactive",
            "complete", "click", "double_click", "hover", "focus", "clear_and_fill", "type_text", "press_key",
            "select_option", "set_checked", "set_range", "scroll_into_view", "scroll_by"];
        NAMES.iter().chain(STYLE_PROPERTIES.iter()).copied().find(|&s| s == name).ok_or_else(|| invalid("unknown static name"))
    }
}

numbers!(u128);
newtype!(BrowserContextId, ProcessIncarnation, wt::ScrollId, CapabilityId, TabHandle, FrameId, DocIncarnation, SiteKey, wt::SurfaceId, wt::CanvasHandle, wt::ImageHandle, wt::SvgHandle, wt::VideoHandle, FontHandle,
    WebA11yStates, WebA11yRef);

use crate::cache_storage::{CacheError, CacheOp, CacheQueryOptions, CacheReply, CacheRequest, CacheResponse};

fields!(CacheRequest, url, method, headers);
fields!(CacheResponse, status, status_text, kind, url, headers, body);
fields!(CacheQueryOptions, ignore_search, ignore_method, ignore_vary);
variants!(CacheOp {
    0 => Names, 1 => Open(name), 2 => Has(name), 3 => DeleteCache(name),
    4 => Match { cache, req, opts, all }, 5 => Keys { cache, req, opts },
    6 => Put { cache, entries }, 7 => Delete { cache, req, opts },
});
variants!(CacheReply {
    0 => Names(names), 1 => Bool(value), 2 => Unit, 3 => Responses(list), 4 => Requests(list),
});
variants!(CacheError {
    0 => Security, 1 => QuotaExceeded, 2 => Type(message), 3 => NotFound, 4 => Io(message),
});

use crate::opfs_store::{OpfsError, OpfsKind, OpfsOp, OpfsReply};

variants!(OpfsKind { 0 => File, 1 => Directory });
variants!(OpfsError {
    0 => InvalidName(name), 1 => NotFound, 2 => TypeMismatch, 3 => InvalidModification,
    4 => NoModificationAllowed, 5 => QuotaExceeded, 6 => Io(reason),
});
variants!(OpfsOp {
    0 => Usage, 1 => Get(name, kind, create), 2 => Remove(name, recursive), 3 => List,
    4 => Size, 5 => Read(at, len), 6 => Write(at, bytes), 7 => Truncate(size), 8 => Replace(bytes),
    9 => Fits(len, new_len), 10 => Flush, 11 => Lock(exclusive), 12 => Unlock,
});
variants!(OpfsReply { 0 => Unit, 1 => Count(n), 2 => Data(bytes), 3 => Entries(list) });

const WIRE_KIND_OPFS_REQUEST: u8 = 11;
const WIRE_KIND_OPFS_REPLY: u8 = 12;

impl OpfsOp {
    pub(crate) fn encode(self, path: &[String]) -> Result<Vec<u8>> {
        encode(WIRE_KIND_OPFS_REQUEST, &(path.to_vec(), self))
    }
    pub(crate) fn decode(bytes: &[u8]) -> Result<(Vec<String>, Self)> { decode(WIRE_KIND_OPFS_REQUEST, bytes) }
}

impl OpfsReply {
    pub(crate) fn encode(value: &std::result::Result<Self, OpfsError>) -> Result<Vec<u8>> {
        encode(WIRE_KIND_OPFS_REPLY, value)
    }
    pub(crate) fn decode(bytes: &[u8]) -> Result<std::result::Result<Self, OpfsError>> {
        decode(WIRE_KIND_OPFS_REPLY, bytes)
    }
}

const WIRE_KIND_CACHE_REQUEST: u8 = 9;
const WIRE_KIND_CACHE_REPLY: u8 = 10;

impl CacheOp {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> { encode(WIRE_KIND_CACHE_REQUEST, self) }
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> { decode(WIRE_KIND_CACHE_REQUEST, bytes) }
}

impl CacheReply {
    pub(crate) fn encode(value: &std::result::Result<Self, CacheError>) -> Result<Vec<u8>> {
        encode(WIRE_KIND_CACHE_REPLY, value)
    }
    pub(crate) fn decode(bytes: &[u8]) -> Result<std::result::Result<Self, CacheError>> {
        decode(WIRE_KIND_CACHE_REPLY, bytes)
    }
}

variants!(WheelDispatch { 0 => Start, 1 => Continue, 2 => Chained, 3 => ContinueProjected, 4 => ContinueSeparate, 5 => ChainedSeparate });
variants!(WheelAct { 0 => Scroll, 1 => Ask, 2 => Step });

variants!(SiteCommand {
    0 => PlaceTab { tab_id, site, history, documents, load, viewport, dpi, dark, network_tools_open },
    1 => OpenTab { tab_id, url, viewport, dpi, dark, network_tools_open },
    2 => CloseTab { tab_id },
    3 => TraverseTo { tab_id, index },
    4 => OpenFrom { tab_id, url, initiator },
    5 => Replace { tab_id, url },
    6 => Page { tab_id, cmd },
    7 => Resize { tab_id, width, height, dpi },
    8 => SetVisible { tab_id, visible },
    9 => SetScrollGestureActive { tab_id, active },
    28 => Popup { tab_id, proxy, origin, action },
    // Tags 10, 11 and 29 lacked document identity. Do not reinterpret them.
    34 => SyncLayerScrolls { tab_id, nav_epoch, doc_incarnation, scroll_seq, root, layers },
    30 => DeliverStorageEvent { tab_id, origin, key, old_value, new_value, url },
    33 => SyncScroll { tab_id, nav_epoch, doc_incarnation, scroll_seq, x, y },
    // Tags 27 and 32 carried no wheel transaction boundary.
    35 => Wheel { tab_id, nav_epoch, doc_incarnation, wheel_seq, dispatch, act, prediction, x, y, dx, dy },
    12 => RenderOpportunity { tab_id, cycle_id, vsync_ns },
    13 => SetPerfMonitoring { tab_id, enabled },
    14 => SetNetworkToolsOpen { tab_id, open },
    15 => HibernateTab { tab_id },
    31 => MemoryPressure(value),
    16 => FontsChanged { generation },
    17 => SetTimezone { timezone },
    18 => SetJitEnabled(value),
    19 => Query { req_id, tab_id, query },
    20 => Terminate,
    23 => CompleteSurfaceLoad { tab_id, nav_epoch, surface_id },
    24 => NavigateSurface { tab_id, nav_epoch, surface_id, navigation },
    22 => DeliverFrameMessage { tab_id, nav_epoch, source, origin, target_origin, payload },
    21 => BindSurface { tab_id, nav_epoch, request, surface_id },
    // Never in a command frame: `encode_command` writes it as its own v7 frame.
    25 => SyncScrolls(value),
    26 => RequestFullScene { tab_id },
    36 => ObserveWheel { tab_id, nav_epoch, doc_incarnation, dispatch, x, y, dx, dy },
    37 => FreezeTab { tab_id },
    38 => ThawTab { tab_id, history, documents, index, viewport, dpi, dark, visible, network_tools_open },
});

variants!(SiteLoad {
    0 => Navigate { url, initiator },
    1 => Replace(value),
    2 => Html { base_url, html },
    3 => Traverse(value), 4 => Transfer(value),
});

fields!(NavigationTransfer, pending, response; local started);

fields!(FetchedDocument, bytes, headers, content_type, mime, final_url, status, timing; local rest);

variants!(SiteEvent {
    16 => FrameNavigation { tab_id, nav_epoch, navigation },
    15 => WheelResult { tab_id, nav_epoch, wheel_seq, remainder },
    0 => History { tab_id, command_seq, updates },
    1 => Navigate { tab_id, command_seq, load },
    2 => Frame(value),
    3 => Resources { tab_id, nav_epoch, frame_rev, ops },
    4 => Page { tab_id, event },
    5 => Runtime { tab_id, event },
    6 => ChromeSnapshot { tab_id, url, title, loading, can_go_back, can_go_forward, stats },
    7 => HoverUrl { tab_id, url },
    8 => NeedsRender { tab_id, has_raf, next_wakeup_ms },
    9 => RenderAck { tab_id, nav_epoch, cycle_id },
    10 => QueryReply { req_id, reply },
    11 => Unresponsive { tab_id, elapsed_ms },
    12 => Crashed { tab_id, reason },
    14 => FrameMessage { tab_id, nav_epoch, message },
    13 => EmbeddedFrames { tab_id, nav_epoch, frames },
    17 => FreezeOutcome { tab_id, document, eligible, approx_bytes },
    18 => Responsive { tab_id },
});

fields!(crate::embedded_navigation::FrameRequestId, navigation, iframe, load);
fields!(FrameNavigation, url, method, content_type, body);
fields!(EmbeddedFrameRequest, request, viewport, sandbox, inline_document);

fields!(BulkHeader, version, backing_alloc, byte_len, checksum_crc32c);
fields!(wt::BorderRadii, tl, tr, br, bl);
fields!(wt::EmbeddedSurfacePlacement, surface_id, frame_id, content_rect, visible_clip_rect, clip_radii,
    transform_to_parent, scroll_id, effective_opacity, paint_order, hit_test_exempt);
fields!(CommittedFrame, doc_incarnation, clip_rect, embedded_surfaces, frame_rev, surface_id, layout_gen, tab_id, nav_epoch, cycle_id, structure_gen,
    ack_scroll_seq, ack_wheel_seq, viewport, dpi, scroll_offset, content_size, min_scroll, can_shift_scroll,
    overscan_rect, non_passive_wheel_rects, shift_plan, nested_scroll_rects, display_list, opacity, perf;
    // The scene is the v7 frame sent beside this one.
    local scene, scene_required, observes_wheel, cancelable_wheel);

variants!(HistoryAction { 0 => Back, 1 => Forward, 2 => Reload, 3 => Stop });

variants!(SiteQuery {
    0 => DomSnapshot { max_nodes },
    1 => NodeStyles { node_id },
    2 => HitTest { point },
    3 => HighlightGeometry { node_id },
    4 => MatchedRules { node_id },
    5 => SetInlineStyleAttr { node_id, css_text },
    6 => SetInspectedNode { node_id },
    7 => InspectedNode, 8 => NetworkSnapshot,
    9 => NetworkEntry { id },
    10 => SetPreserveNetworkLog { preserve },
    11 => ClearNetworkLog, 12 => StartPerfRecording, 13 => StopPerfRecording, 14 => PerfRolling,
    15 => PerfClear,
    16 => RecordRenderProfile { raster_plan_us, raster_draw_us, gpu_upload_us, glyph_hit_pct, image_hit_pct, svg_hit_pct, culled_items, layers },
    17 => Sources,
    18 => SourceContent { id },
    19 => StorageEntries { kind },
    20 => SetStorageEntry { kind, key, value },
    21 => RemoveStorageEntry { kind, key },
    22 => ClearStorage { kind },
    23 => FindInPage { query },
    24 => A11ySnapshot { filter },
    25 => A11yDiff { since_snapshot_id, filter },
    26 => A11yPageState,
    27 => A11yNetworkTail { limit, only_errors, since_id },
    28 => A11ySettleStatus,
    29 => A11yCheckCondition { condition, options },
    30 => A11yExecute { action },
    31 => A11yGrant { actions },
    32 => A11yRegisterPermissionPrompt { prompt, document },
    33 => A11yClearPermissionPrompt { prompt_id },
    34 => JitStats,
    35 => Custom { kind, payload }, 36 => RenderWork,
    37 => A11yExecuteGranted { grant },
    38 => A11yOsSnapshot { window },
    39 => CreateIsolatedWorld { doc_incarnation },
    40 => DestroyIsolatedWorld { doc_incarnation, realm_id, realm_incarnation },
    41 => EvalInWorld { doc_incarnation, realm_id, realm_incarnation, source },
    42 => PageClock { doc_incarnation, advance },
    43 => History { doc_incarnation, action, index },
    44 => WebMcpList,
    45 => WebMcpInvoke(invocation),
    46 => WebMcpCancel { call_id },
});

variants!(SiteReply {
    0 => Done, 1 => Error(value), 2 => DomSnapshot(value), 3 => NodeStyles(value, extra),
    4 => HitTest(value), 5 => HighlightGeometry(value), 6 => MatchedRules(value), 7 => InspectedNode(value),
    8 => NetworkSnapshot { revision, entries },
    9 => NetworkEntry(value), 10 => StopPerfRecording(value),
    11 => PerfRolling { revision, recording, frames, stats },
    12 => Sources(value), 13 => SourceContent(value), 14 => StorageEntries(value),
    15 => SetStorageEntry(value), 16 => RemoveStorageEntry(value), 17 => FindInPage(value),
    18 => A11ySnapshot(value), 19 => A11yDiff(value), 20 => A11yPageState(value),
    21 => A11yNetworkTail(value), 22 => A11ySettleStatus(value), 23 => A11yCheckCondition(value),
    24 => A11yExecute(value), 25 => A11yGrant(value), 26 => JitStats(value),
    27 => Custom { kind, payload }, 28 => RenderWork(value), 29 => A11yOsSnapshot(value),
    30 => IsolatedWorld { realm_id, realm_incarnation, doc_incarnation },
    31 => WorldResult(value), 32 => PageClock(value),
    33 => HistoryDone { command_seq },
    34 => WebMcpTools(tools),
    35 => WebMcpResult(outcome),
});

variants!(SiteError {
    0 => Timeout, 1 => Busy, 2 => Disconnected, 3 => Crashed(value), 4 => TabNotFound(value),
    5 => ProtocolMismatch { expected, found }, 6 => InvalidMessage(value),
});

fields!(Pending, url, intent, restore, referrer, referrer_policy);

variants!(Intent {
    0 => Push, 1 => Replace, 2 => ReplaceDocument, 3 => Traverse(value),
});

variants!(Restore {
    0 => Offset(value), 1 => Fragment(value),
});

fields!(NavigationInitiator, origin, document_url, referrer_policy, user_activated, opener_group_id,
    opener_tab_id, popup_proxy_id, noopener, target, popup_action, opener_strict, opener_allow_popups, body);

fields!(crate::session::navigation::PostBody, content_type, bytes);

variants!(MemoryPressureLevel { 0 => Moderate, 1 => Critical });

variants!(PopupAction {
    0 => Open,
    1 => Close,
    2 => Focus,
    3 => Message { target_origin, data },
    4 => Sever,
    5 => Navigate,
    6 => Replace,
});

impl WirePayload {
    pub(crate) fn popup_bytes(&self) -> Result<Vec<u8>> { encode(9, self) }
    pub(crate) fn from_popup(bytes: &[u8]) -> Result<Self> { decode(9, bytes) }
}

impl Wire for History {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.entries.put(out)?;
        self.cursor.put(out)?;
        self.updates.put(out)
    }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let entries = Vec::get(input)?;
        let cursor = usize::get(input)?;
        if cursor >= entries.len().max(1) { return Err(invalid("history cursor")); }
        Ok(Self { entries, cursor, updates: Wire::get(input)? })
    }
}

fields!(HistoryEntry, url, state_json, html, scroll, document);

variants!(HistoryUpdate {
    0 => Push(value),
    1 => Set { index, entry },
    2 => Go(value),
    3 => Renumber { old, new },
    4 => Scroll { document, scroll },
});

fields!(RenderWorkStats, boxes_laid_out, display_lists_rebuilt);

fields!(PageStats, dom_nodes, layout_boxes, display_items, fonts_loaded, images_loaded, stylesheets_loaded,
    load_ms, scripts_executed, js_ops, js_errors);

variants!(RuntimeEvent {
    0 => Page(value),
    1 => OpenUrl { url, new_tab, initiator },
    2 => Resource(value), 3 => HoverUrlChanged(value),
    4 => NavigationStateChanged { can_go_back, can_go_forward },
    5 => StatsUpdated(value),
    6 => MediaPermissionPrompt { request_id, origin, audio, video },
    7 => MediaCaptureStateChanged(value),
    8 => WebAudioBlocked { origin },
    9 => WebAudioActive { origin, active },
    10 => AudioPlaybackChanged { playing },
    11 => DownloadRequested { id, url, filename, mime, bytes },
    12 => FaviconChanged(value),
    13 => DownloadStarted { id, url, referrer, filename, mime, total_bytes },
    14 => DownloadChunk { id, bytes },
    15 => DownloadFinished { id },
    16 => DownloadFailed { id, error },
    17 => WebMcpToolsChanged { doc_incarnation, tool_count },
});

variants!(FaviconImage {
    0 => Rgba { width, height, rgba },
    1 => Svg { source },
});

variants!(ResourceOp {
    0 => Clear,
    1 => PutFont { handle, family, weight_min, weight_max, italic, unicode_ranges, sfnt_bytes },
    2 => SetFontOrder { handles },
    3 => RemoveFont { handle },
    4 => PutCanvasRgba { handle, width, height, rgba },
    5 => RemoveCanvas { handle },
    6 => PutCanvasGpu { handle, surface },
    7 => PutImageRgba { handle, width, height, rgba },
    8 => PutSvg { handle, source },
    9 => RemoveSvg { handle },
    // The local compositor borrows the decoder's live queue. Across a process boundary only
    // the committed picture travels, as on a CPU readback.
    10 => PutVideoFrame { handle, frame; local schedule },
    11 => RemoveVideo { handle },
    12 => PutImageEncoded { handle, width, height, rgba, encoded, max_dim },
    13 => RemoveImage { handle },
});

variants!(Origin {
    0 => Tuple { scheme, host, port },
    1 => Opaque(value),
});

fields!(NetTiming, dns_us, tcp_us, tls_us, ttfb_us, download_us, total_us, conn_id, tls_version, tls_cipher,
    connection_reused, protocol, transfer_bytes);

variants!(HttpProtocol {
    0 => Unknown, 1 => Http10, 2 => Http11, 3 => Http2, 4 => Http3, 5 => Local,
});

variants!(ReferrerPolicy {
    0 => NoReferrer, 1 => NoReferrerWhenDowngrade, 2 => Origin, 3 => OriginWhenCrossOrigin, 4 => SameOrigin,
    5 => StrictOrigin, 6 => StrictOriginWhenCrossOrigin, 7 => UnsafeUrl,
});

fields!(Point, x, y);

fields!(Size, width, height);

fields!(Rect, x, y, width, height);

fields!(EdgeSizes, top, right, bottom, left);

// Values 0 and 1 still denote ordinary and fixed rectangles with no containment.
impl Wire for NestedScrollRect {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.rect.put(out)?;
        out.push(self.is_fixed as u8 | (self.contained[0] as u8) << 1 | (self.contained[1] as u8) << 2 | (self.projected as u8) << 3);
        self.scroll_offset.put(out)?;
        self.min_scroll.put(out)?;
        self.max_scroll.put(out)?;
        self.sticky.put(out)
    }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let rect = Wire::get(input)?;
        let flags = u8::get(input)?;
        if flags > 15 { return Err(invalid("unknown scroll rectangle flags")); }
        Ok(Self { rect, is_fixed: flags & 1 != 0, contained: [flags & 2 != 0, flags & 4 != 0], projected: flags & 8 != 0,
            scroll_offset: Wire::get(input)?, min_scroll: Wire::get(input)?, max_scroll: Wire::get(input)?, sticky: Wire::get(input)? })
    }
}

fields!(ScrollShiftPlan, fixed_indices, sticky_slots);

fields!(StickyTransformSlot, item_index, base_transform, natural_pos, box_size, cb_rect, port_size, insets);

fields!(StickyClamp, natural_pos, box_size, cb_rect, port_size, insets);

fields!(StickyInsets, top, right, bottom, left, end_wins_x, end_wins_y);

fields!(PerfRollingStats, fps, p50_ms, p95_ms, max_ms, dom_nodes, style_dirty_count, layout_passes,
    layout_boxes, display_items, culled_items, layers, glyph_cache_hit_pct, image_cache_hit_pct,
    svg_cache_hit_pct, js_heap_bytes, js_gc_runs, total_thrash_events);

fields!(PerfFrameSample, frame_seq, timestamp_ms, frame_total_us, phases, dom_nodes, style_dirty_count,
    layout_passes, forced_sync_layouts, layout_boxes, display_items, js_heap_bytes, js_gc_pauses,
    inflight_network);

fields!(FramePhaseTimings, html_parse_us, dom_reconcile_us, style_engine_us, style_recalc_us,
    style_parallel_threads, layout_build_us, layout_bfc_us, layout_flex_us, layout_grid_us, layout_ifc_us,
    layout_table_us, layout_subframes_us, layout_total_us, paint_build_us, raster_plan_us, raster_draw_us,
    gpu_upload_us, js_exec_us, js_timers_us, js_raf_us, js_microtasks_us, js_gc_us, net_wait_us);

fields!(PerfSlowElement, node_id, label, kind, total_us, self_us);

fields!(PerfTrace, url, duration_ms, frames, stats, slowest_elements, hot_selectors, layout_thrash);

fields!(PerfThrashEvent, frame_seq, timestamp_ms, forced_layouts, wasted_us);

fields!(HotSelectorStat, selector, source, candidates, bloom_rejected, full_checks, matches);

fields!(MatchedDecl, name, value, important, overridden);

fields!(MatchedRuleInfo, selector, specificity, origin, media_text, layer_name, declarations);

variants!(RuleOriginKind {
    0 => UserAgent, 1 => PresentationalHint, 2 => InlineStyleTag(value), 3 => ExternalStylesheet(value),
    4 => AdoptedStylesheet(value),
});

fields!(ActiveCaptureState, camera_active, mic_active, active_video_tracks, active_audio_tracks);

variants!(DevToolsNetState {
    0 => Pending, 1 => Finished, 2 => Failed,
});

fields!(DevToolsNetEntry, id, nav_id, state, method, url, resource_kind, category, status, mime, protocol,
    transfer_bytes, decoded_bytes, start_offset_ms, duration_ms, timing, redirect_count, request_headers,
    response_headers, response_preview, preview_truncated, error);

variants!(DevToolsResourceCategory {
    0 => Doc, 1 => Css, 2 => Js, 3 => FetchXhr, 4 => Img, 5 => Font, 6 => Media, 7 => Other,
});

variants!(DevToolsStorageKind {
    0 => Local, 1 => Session,
});

fields!(DevToolsSourceEntry, id, kind, name, url, byte_len, line_count);

variants!(DevToolsSourceKind {
    0 => Document, 1 => Stylesheet, 2 => InlineStyle, 3 => Script, 4 => InlineScript, 5 => Module,
});

fields!(DevToolsDomSnapshot, doc_id, dom_generation, nodes);

fields!(DevToolsDomNode, node_id, parent_id, depth, tag, id_attr, classes, attrs, text_preview, child_count,
    is_iframe, has_shadow_root);

fields!(DevToolsBoxModel, border_box, padding_box, content_box, margin, padding, border);

fields!(DevToolsHighlightGeometry, node_id, tag, id_attr, classes, margin_box, border_box, padding_box,
    content_box, margin, border, padding);

fields!(DevToolsMatchedStyles, inline_attr, inline_decls, rules);

fields!(DevToolsStyleEntry, name, value);

fields!(JitStats, enabled, supported, js_backend_active, wasm_backend_active, js, wasm);

fields!(JitCounters, compiled_funcs, declined_funcs, jit_calls, interpreter_fallbacks, code_mappings_created,
    live_code_mappings);

variants!(WebA11yRole {
    0 => Generic, 1 => Document, 2 => Group, 3 => Region, 4 => Main, 5 => Navigation, 6 => Banner,
    7 => ContentInfo, 8 => Complementary, 9 => Search, 10 => Form, 11 => Article, 12 => Figure,
    13 => Heading, 14 => Paragraph, 15 => StaticText, 16 => List, 17 => ListItem, 18 => Table, 19 => Row,
    20 => Cell, 21 => ColumnHeader, 22 => RowHeader, 23 => Grid, 24 => Tree, 25 => TreeItem,
    26 => Separator, 27 => Note, 28 => Toolbar, 29 => Status, 30 => Alert, 31 => Log, 32 => Timer,
    33 => Tooltip, 34 => Dialog, 35 => AlertDialog, 36 => Button, 37 => ToggleButton, 38 => Link,
    39 => TextBox, 40 => SearchBox, 41 => PasswordBox, 42 => TextArea, 43 => CheckBox, 44 => Radio,
    45 => RadioGroup, 46 => Switch, 47 => ComboBox, 48 => ListBox, 49 => Option, 50 => Menu, 51 => MenuBar,
    52 => MenuItem, 53 => MenuItemCheckBox, 54 => MenuItemRadio, 55 => TabList, 56 => Tab, 57 => TabPanel,
    58 => Slider, 59 => SpinButton, 60 => ProgressBar, 61 => Meter, 62 => DisclosureButton, 63 => ColorWell,
    64 => FileUpload, 65 => Img, 66 => Canvas, 67 => Video, 68 => Audio, 69 => Iframe,
});

variants!(WebA11yToggle {
    0 => None, 1 => Off, 2 => On, 3 => Mixed,
});

variants!(WebA11yLive {
    0 => Off, 1 => Polite, 2 => Assertive,
});

fields!(WebA11yRange, min, max, now, step);

fields!(AiContentLimits, max_nodes, max_name_bytes, max_value_bytes, max_desc_bytes, max_snapshot_bytes,
    max_occlusion_probes, max_depth);

fields!(WebA11yFilter, interactive_only, viewport_only, root, limits);

fields!(WebA11yWindow, around, max_nodes);

fields!(WebA11yOptionSummary, value, label, selected, disabled);

fields!(WebA11yNode, stable_key, ref_id, parent_key, depth, role, tag, input_type, name, description, value,
    placeholder, href, states, toggle, live, level, range, options, bounds, clipped_bounds, hit_point,
    is_captcha);

variants!(AiPermissionKind {
    0 => Camera, 1 => Microphone, 2 => Geolocation, 3 => Notifications, 4 => WebRtc, 5 => WebGl,
    6 => WebGpu, 7 => ClipboardRead, 8 => Midi, 9 => FileSystem,
});

fields!(AiPermissionPrompt, prompt_id, origin, kind, message);

variants!(AiSecurityNotice {
    0 => CaptchaDetected { kind, container_ref, message },
    1 => PermissionPromptPending { prompt_id, kind, origin },
});

fields!(WebA11ySnapshot, snapshot_id, doc_id, dom_generation, url, title, viewport, content_size, scroll,
    focused_ref, focused_key, nodes, total_candidates, omitted_nodes, truncated_by_bytes, security_notices);

fields!(WebA11yNodeDelta, stable_key, ref_id, role, name, changed_fields);

fields!(WebA11yRemoved, stable_key, ref_id, role, name);

fields!(WebA11yDiff, base_snapshot_id, snapshot_id, doc_id, dom_generation, full_reset, url_changed,
    title_changed, scroll_changed, focus_changed, added, removed, changed, unchanged_count, security_notices,
    full_snapshot);

variants!(AiLocator {
    0 => Ref { ref_id, snapshot_id },
    1 => Css { selector, nth },
    2 => Aria { role, name, name_contains, nth },
    3 => Part { stable_key, doc_id, dom_generation },
});

variants!(AiScrollAlign {
    0 => Start, 1 => Nearest, 2 => Center, 3 => End,
});

variants!(AiBrowserAction {
    0 => Click { target, button },
    1 => DoubleClick { target },
    2 => Hover { target },
    3 => Focus { target },
    4 => TypeText { target, text, submit },
    5 => ClearAndFill { target, text, submit },
    6 => PressKey { target, key, code, shift, ctrl, alt, meta },
    7 => SelectOption { target, value, label, index },
    8 => SetChecked { target, checked },
    9 => SetRangeValue { target, value },
    10 => ScrollIntoView { target, align },
    11 => ScrollBy { target, dx, dy },
});

variants!(AiActionError {
    0 => StaleElementRef { ref_id, reason, snapshot_generation, current_generation },
    1 => ElementNotFound { detail },
    2 => ElementDisabled { detail },
    3 => ElementNotEditable { detail },
    4 => ElementOccluded { detail, occluder_tag },
    5 => InvalidLocator { detail },
    6 => InvalidArgument { detail },
    7 => CaptchaDetected { kind, message },
    8 => PermissionRequiresHuman { kind, origin },
    9 => NavigationDisallowed { url, reason },
    10 => UnsupportedEngine { detail },
    11 => NotAuthorized { detail },
});

fields!(AiGrantScope, context_id, tab_id);

fields!(AiGrantTarget, frame_id, node, node_gen, role, name, leads_to, protected);

fields!(AiActionGrant, scope, doc_incarnation, url, action, target);

fields!(AiActionResult, action, target_ref, navigated, dom_generation_before, dom_generation_after, summary);

fields!(AiSettleOptions, timeout_ms, quiet_ms, ignore_continuous_anims, max_raf_ticks);

variants!(AiWaitCondition {
    0 => Settled, 1 => LoadComplete,
    2 => SelectorVisible { selector },
    3 => SelectorHidden { selector },
    4 => RoleName { role, name_contains },
    5 => TextPresent { text },
    6 => UrlContains { substring },
});

fields!(AiSettleStatus, loading, ready_state_complete, inflight_subresources, inflight_fetches, inflight_xhrs,
    pending_raf, smooth_scroll_active, dirty_pipeline, pending_observers, dom_generation);

fields!(AiNetworkEntry, id, method, url, resource_kind, status, mime, bytes, duration_ms, error);

fields!(AiPageState, url, title, loading, ready_state, can_go_back, can_go_forward, viewport, content_size,
    scroll, doc_id, dom_generation, active_element_ref, active_element_role, dom_nodes, layout_boxes, js_errors,
    inflight_network, pending_permissions, security_notices);

newtype!(PortId);
fields!(FrameMessage, child, target_origin, payload);
variants!(crate::stream_transfer::StreamKind { 0 => Readable, 1 => Writable, 2 => Transform });
variants!(WireValue {
    0 => Undefined, 1 => Null, 2 => Bool(value), 3 => Int(value), 4 => Float(value),
    5 => BigInt { neg, mag_le }, 6 => Str(value), 7 => NodeRef(index), 8 => Utf16(units),
});
variants!(WireNode {
    0 => PlainObject(props), 1 => Array { len, entries, props }, 2 => Date(time),
    3 => RegExp { pattern, flags }, 4 => BoxedBool(value), 5 => BoxedNumber(value), 6 => BoxedString(value),
    7 => ArrayBuffer(bytes), 8 => TypedArray { kind, buffer_node, byte_offset, len },
    9 => DataView { buffer_node, byte_offset, byte_len }, 10 => Map(entries), 11 => Set(values),
    12 => Error { kind, name, message, cause }, 13 => DomException { name, message },
    14 => Blob { mime, bytes, file_name, last_modified }, 15 => Port(index),
    16 => ImageBitmap { width, height, rgba, premultiplied, wide }, 17 => Geometry { kind, values },
    18 => CryptoKey(key), 19 => Stream { kind, port }, 20 => VideoFrame { values, bytes },
    21 => OffscreenCanvas { width, height, placeholder_bridge }, 22 => MediaSourceHandle(bridge),
    23 => ImageData { width, height, space, float, data }, 24 => WasmModule(module),
    25 => ResizableArrayBuffer { bytes, max_byte_length },
    26 => BoxedUtf16(units), 27 => BoxedBigInt { neg, mag_le },
    28 => TrackingView { kind, buffer_node, byte_offset }, 29 => FileList(files),
});
// A Blob leaves its process as bytes read from its backing; within one it is shared.
impl Wire for crate::structured_wire::WireBlob {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        if self.0.byte_len() > crate::structured_wire::MAX_WIRE_BYTES as u64 {
            return Err(invalid("Blob exceeds wire limit"));
        }
        let bytes = self.0.bytes().map_err(|_| invalid("unreadable Blob"))?;
        bytes.len().put(out)?;
        u8::put_slice(&bytes, out)
    }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok(Self(crate::blob_js::BlobData::new(Vec::get(input)?, ""))) }
}
// A `MediaSourceHandle`'s bridge joins two threads of one process.
impl Wire for crate::structured_wire::BridgeWire {
    fn put(&self, _: &mut Vec<u8>) -> Result<()> { Ok(()) }
    fn get(_: &mut Decoder<'_>) -> Result<Self> { Ok(Self::default()) }
}
// A `WebAssembly.Module` cannot leave its agent cluster, so not its process either.
impl Wire for crate::structured_wire::ModuleWire {
    fn put(&self, _: &mut Vec<u8>) -> Result<()> { Ok(()) }
    fn get(_: &mut Decoder<'_>) -> Result<Self> { Ok(Self::default()) }
}
// A `CryptoKey`'s material stays in its process: only its presence is sent.
impl Wire for crate::subtle_js::WireKey {
    fn put(&self, _: &mut Vec<u8>) -> Result<()> { Ok(()) }
    fn get(_: &mut Decoder<'_>) -> Result<Self> { Ok(Self::default()) }
}

newtype!(StorageAreas);
variants!(Web3dApi { 0 => WebGl1, 1 => WebGl2, 2 => WebGpu });
variants!(MediaDeviceKind { 0 => AudioInput, 1 => VideoInput, 2 => AudioOutput, 3 => Display });
variants!(BrokerOp {
    0 => Network { origin, local, file }, 1 => Clipboard { origin, write },
    2 => Download { origin }, 3 => ReadVideo { tab, frame, document },
    4 => ReadAudio { tab, frame, document }, 5 => Storage { areas, bytes },
    6 => Gpu { origin, api, bytes }, 7 => Capture { origin, kind, source },
    8 => Messaging { origin, broadcast }, 9 => ServiceWorker { url },
});

impl Wire for std::time::Duration {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { (self.as_secs(), self.subsec_nanos()).put(out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let (seconds, nanos) = Wire::get(input)?;
        if nanos >= 1_000_000_000 { return Err(invalid("nanoseconds")); }
        Ok(Self::new(seconds, nanos))
    }
}

variants!(WireProfile { 0 => SafariMacOs, 1 => ChromiumMacOs });
variants!(WebGpuPolicy { 0 => Disabled, 1 => PromptPerOrigin, 2 => AllowAll });
variants!(wt::ClipboardReadPolicy { 0 => DenyAll, 1 => PromptPerOrigin, 2 => AllowAllForTests });
variants!(WebAudioPolicy { 0 => Disabled, 1 => PromptPerOrigin, 2 => AllowAll });
variants!(AudioAutoplayPolicy { 0 => RequireUserGesture, 1 => Allow });
variants!(MediaDevicePolicy { 0 => DenyByDefault, 1 => AllowAllForTests });
variants!(WebRtcPolicy { 0 => Disabled, 1 => PromptPerOrigin, 2 => AllowAll });
variants!(IcePrivacyPolicy { 0 => MdnsOrRelayUntilPermission, 1 => RelayOnly, 2 => Full });
fields!(RtcPolicyConfig, enable_webrtc, webrtc_policy, ice_privacy, allow_loopback_ice, allow_private_ice,
    max_peer_connections, max_data_channels_per_pc, max_transceivers_per_pc, max_ice_candidates_per_pc,
    max_ice_servers, max_sdp_bytes);
#[cfg(feature = "audio")]
fields!(AudioLimits, max_nodes_per_context, max_connections_per_context, max_contexts_per_origin,
    max_decoded_buffer_bytes, max_delay_time_secs, max_automation_events, max_convolver_frames,
    max_waveshaper_curve_len, max_periodic_wave_len, max_offline_frames, max_commands_per_quantum);
fields!(wt::media::CodecCapability, supported, hardware, max_width, max_height, ten_bit);
// Version 3 keeps the original fixed layout. Extended init records append VP8 after the config.
fields!(wt::media::MediaCodecSupport, h264, hevc, vp9, av1, aac, opus, vorbis, mp3, flac; local vp8);

// Only these two fields vary in the sanitized HAL identity. Never intern wire strings.
const VENDORS: &[&str] = &[wt::SanitizedAdapterInfo::DEFAULT.vendor, "", "apple", "nvidia", "amd", "intel"];
const ARCHITECTURES: &[&str] = &["", "hal-metal", "hal-vulkan", "hal-d3d11", "hal-gl", "hal-nvchannel",
    "hal-agx", "hal-mali", "hal-amd", "hal-intel", "hal-headless", "hal-native"];

impl Wire for wt::SanitizedAdapterInfo {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        let Self { vendor, architecture, .. } = *self;
        if *self != (Self { vendor, architecture, ..Self::DEFAULT }) { return Err(invalid("GPU identity")); }
        for (names, value) in [(VENDORS, vendor), (ARCHITECTURES, architecture)] {
            let index = names.iter().position(|&s| s == value).ok_or_else(|| invalid("GPU identity"))?;
            out.push(index as u8);
        }
        Ok(())
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let vendor = *VENDORS.get(u8::get(input)? as usize).ok_or_else(|| invalid("GPU vendor"))?;
        let architecture = *ARCHITECTURES.get(u8::get(input)? as usize).ok_or_else(|| invalid("GPU architecture"))?;
        Ok(Self { vendor, architecture, ..Self::DEFAULT })
    }
}

fields!(wt::GpuLimits, max_vram_bytes_per_origin, max_buffer_size, max_texture_dim_2d, max_texture_dim_3d,
    max_texture_array_layers, max_buffers_per_origin, max_textures_per_origin, max_pipelines_per_origin,
    max_contexts_per_origin, max_draws_per_frame, max_dispatches_per_frame, max_color_attachments,
    max_vertex_attribs, max_sampled_textures_per_stage, max_uniform_buffers_per_stage, max_storage_buffers_per_stage,
    max_compute_workgroup_size, max_compute_invocations, max_compute_workgroups_per_dim, max_compute_workgroup_storage_size);
fields!(wt::gpu::GpuInitInfo, adapter_info, limits, supports_shader_f16, blends_float32);
fields!(RendererInitConfig, wire_profile, user_agent, accept_language, fetch_favicons, max_import_depth,
    max_subresources, max_argon2_memory_kib, enable_js, deterministic_clock, jit_enabled, script_ops_budget, sync_xhr_timeout,
    turn_ops_budget, turn_time_budget, worklet_ops_budget, max_js_heap_bytes, max_canvas_bytes, max_call_depth,
    max_native_stack_bytes, max_microtasks_per_turn, max_blob_bytes, max_modules_per_document,
    max_module_graph_depth, max_fonts_per_document, max_font_bytes, max_blob_urls, max_animations,
    max_websockets, max_ws_message_bytes, max_timers, max_dom_nodes, max_shadow_depth, max_custom_elements,
    max_adopted_stylesheets, max_inflight_fetches, fetch_workers, storage_quota_bytes, embedded_document,
    skip_service_worker, enable_ahem_font, max_video_buffer_bytes, max_audio_buffer_bytes, max_workers_per_document,
    web_gpu_policy, clipboard_read_policy, web_audio_policy, audio_autoplay, media_device_policy, rtc_config,
    #[cfg(feature = "audio")] audio_limits, media_capabilities, gpu_init);


variants!(BrokerError {
    0 => UnsupportedVersion { expected, found },
    1 => UnknownCapability(id), 2 => Revoked(id), 3 => Expired(id),
    4 => PeerMismatch { expected_process, actual_process },
    5 => ContextMismatch { expected_context, actual_context },
    6 => ContextDraining(id), 7 => ScopeViolation { detail },
    8 => QuotaExceeded { limit, requested }, 9 => Unavailable(message),
});

// Structured clones are flat node tables. Check the depth of the logical
// graph too, allowing back-edges without recursively following cycles.
impl Wire for WirePayload {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.root.put(out)?;
        self.nodes.put(out)?;
        self.ports.put(out)?;
        self.stream_ports.put(out)
    }

    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let payload = Self {
            root: Wire::get(input)?, nodes: Wire::get(input)?,
            ports: Wire::get(input)?, stream_ports: Wire::get(input)?,
        };
        if payload.stream_ports > payload.ports.len() { return Err(invalid("stream port count")); }
        for node in &payload.nodes {
            if let WireNode::ResizableArrayBuffer { bytes, max_byte_length } = node {
                if bytes.len() > *max_byte_length || *max_byte_length > crate::structured_wire::MAX_WIRE_BYTES {
                    return Err(invalid("resizable ArrayBuffer bounds"));
                }
            }
        }
        let mut depths = vec![0; payload.nodes.len()];
        if let WireValue::NodeRef(root) = payload.root {
            node_depth(&payload.nodes, &mut depths, root, MAX_WIRE_NESTING_DEPTH)?;
        }
        Ok(payload)
    }
}

fn node_depth(nodes: &[WireNode], depths: &mut [u8], index: u32, remaining: u8) -> Result<u8> {
    let i = index as usize;
    let node = nodes.get(i).ok_or_else(|| invalid("node reference"))?;
    if depths[i] == u8::MAX { return Ok(0); }
    if remaining == 0 || depths[i] > remaining { return Err(invalid("clone depth")); }
    if depths[i] != 0 { return Ok(depths[i]); }
    depths[i] = u8::MAX;
    let mut height = 1;
    let mut visit = |v: &WireValue| -> Result<()> {
        if let WireValue::NodeRef(child) = v {
            height = height.max(1 + node_depth(nodes, depths, *child, remaining - 1)?);
        }
        Ok(())
    };
    match node {
        WireNode::PlainObject(props) => for (_, v) in props { visit(v)?; },
        WireNode::Array { entries, props, .. } => {
            for (_, v) in entries { visit(v)?; }
            for (_, v) in props { visit(v)?; }
        }
        WireNode::Map(pairs) => for (k, v) in pairs { visit(k)?; visit(v)?; },
        WireNode::Set(values) | WireNode::FileList(values) => for v in values { visit(v)?; },
        WireNode::Error { cause: Some(v), .. } => visit(v)?,
        WireNode::ImageData { data, .. } => visit(data)?,
        WireNode::TypedArray { buffer_node, .. } | WireNode::DataView { buffer_node, .. }
        | WireNode::TrackingView { buffer_node, .. } =>
            visit(&WireValue::NodeRef(*buffer_node))?,
        _ => {}
    }
    depths[i] = height;
    Ok(height)
}

// ---- Scene records. They exist only in the SCENE_WIRE_VERSION extension. ----

fields!(wt::Color, r, g, b, a);
variants!(wt::BorderStyle { 0 => None, 1 => Hidden, 2 => Solid, 3 => Dashed, 4 => Dotted, 5 => Double });
variants!(wt::BlendMode {
    0 => Normal, 1 => Multiply, 2 => Screen, 3 => Overlay, 4 => Darken, 5 => Lighten, 6 => ColorDodge, 7 => ColorBurn,
    8 => HardLight, 9 => SoftLight, 10 => Difference, 11 => Exclusion, 12 => Hue, 13 => Saturation, 14 => Color,
    15 => Luminosity,
});
variants!(wt::FilterOp { 0 => Blur(sigma), 1 => ColorMatrix(matrix), 2 => DropShadow { offset, blur, color } });
variants!(wt::ClipShape { 0 => Ellipse { center, radii }, 1 => Polygon { points, even_odd } });
variants!(wt::DecorationStyle { 0 => Solid, 1 => Double, 2 => Dotted, 3 => Dashed, 4 => Wavy });
fields!(wt::TextDecoration, underline, overline, line_through, color, style, thickness, underline_offset);
variants!(wt::FormControlKind {
    0 => Button { label, pressed }, 1 => TextInput { value, placeholder, password, focused, caret },
    2 => Checkbox { checked }, 3 => Radio { checked }, 4 => Select { selected_label }, 5 => Range { value, focused, active },
});
fields!(wt::GradientStop, offset, color);
variants!(wt::GradientKind { 0 => Linear { angle_deg }, 1 => Radial { center, radii }, 2 => Conic { center, from_deg } });
fields!(wt::GradientFill, kind, stops, repeating);
variants!(wt::PictureRef { 0 => Image(image), 1 => Svg(svg) });
fields!(wt::TextSpan, start, len);
fields!(wt::SvgClipPathData, bbox, svg, clip_id);
fields!(wt::PushFilterData, bounds, ops);
fields!(wt::SvgFilterData, bounds, bbox, svg, filter, current_color);
fields!(wt::BackdropFilterData, rect, radii, ops);
fields!(wt::SvgMaskData, bounds, bbox, svg, mask_id, luminance);
fields!(wt::Transform3DData, matrix, backface_hidden);
fields!(wt::Plane3DData, matrix, bounds, backface_hidden);
fields!(wt::FillGradientData, rect, radii, tile, pitch, fill);
fields!(wt::FillImageData, rect, radii, tile, pitch, picture);
fields!(wt::BoxShadowData, rect, offset, blur, spread, color, radii, inset);
fields!(wt::BorderData, rect, widths, colors, styles, radii);
fields!(wt::FormControlData, rect, kind, font_size, disabled, face, accent, ink);
variants!(wt::DisplayItem {
    0 => PushClip { rect, radii }, 1 => PushClipShape(shape), 2 => PushSvgClipPath(clip), 3 => PopClip,
    4 => PushFilter(filter), 5 => PushSvgFilter(filter), 6 => PopFilter, 7 => BackdropFilter(filter),
    8 => PushOpacity(opacity), 9 => PopOpacity, 10 => SetImageRendering { pixelated }, 11 => PushMask { bounds },
    12 => MaskSource { luminance }, 13 => PushSvgMask(mask), 14 => PopMask, 15 => PushGroup { blend, isolate },
    16 => PopGroup, 17 => PushTransform(matrix), 18 => PopTransform, 19 => PushTransform3D(transform),
    20 => PopTransform3D, 21 => PushScene3D, 22 => BeginPlane3D(plane), 23 => EndPlane3D, 24 => PopScene3D,
    25 => PushScroll { id, offset }, 26 => PopScroll, 27 => FillRect { rect, color, radii },
    28 => FillGradient(fill), 29 => FillImage(fill), 30 => BoxShadow(shadow), 31 => Border(border),
    32 => TextRun { pos, max_width, span, font_id, color, decoration }, 33 => DrawImage { rect, image },
    34 => DrawSvg { rect, svg }, 35 => SurfaceHitRegion { surface_id, rect, radii },
    36 => EmbedSurface { surface_id, rect, clip_radii }, 37 => DrawCanvas { rect, canvas },
    38 => DrawVideo { rect, video }, 39 => FormControl(control),
});

variants!(wt::display_list::TimelineBinding {
    0 => DocumentTime, 1 => ScrollTimeline { scroller_node, horizontal, start_px, end_px },
    2 => ViewTimeline { scroller_node, horizontal, start_px, end_px },
});
variants!(wt::display_list::CompositorValue {
    0 => Transform(matrix), 1 => Opacity(opacity), 2 => ClipPath(rect, radii), 3 => Filter(op),
});
fields!(wt::display_list::CompositorKeyframe, offset, value, easing);
fields!(wt::display_list::CompositorAnimTrack, id, node, timeline, elapsed_ms, duration_ms, playback_rate, iterations,
    reverse, alternate, easing, keyframes);

newtype!(wt::FontTableId, wt::PropertyNodeKey, wt::TransformNodeId, wt::ClipNodeId, wt::EffectNodeId, wt::ScrollNodeId,
    wt::PaintBlockId);
fields!(wt::LayoutBoxId, slot, gen);
fields!(wt::ScrollKey, placement_id, scroll_node);
variants!(wt::ExternalSurfaceId { 0 => Video(video), 1 => Canvas(canvas), 2 => Embedded(surface) });
fields!(wt::InternedFontId, catalog_gen, index);
fields!(wt::PropertyRef, transform, clip, effect);
fields!(wt::TransformValue, matrix);
fields!(wt::StickyInsets, top, right, bottom, left, end_wins_x, end_wins_y);
fields!(wt::StickyConstraint, scrollports, natural_rect, containing_rect, insets);
variants!(wt::TransformOp { 0 => Matrix(value), 1 => Scroll(scroll), 2 => Sticky(sticky), 3 => StickyHeld { offset, scrollports } });
fields!(wt::TransformNode, key, parent, op, flattens, backface_hidden);
fields!(wt::ClipValue, rect, radii);
fields!(wt::ClipNode, key, parent, transform, value);
fields!(wt::EffectValue, opacity, blend, isolate, filters, backdrop_filters);
fields!(wt::EffectNode, key, parent, transform, clip, value);
fields!(wt::ScrollRangeAndOffset, min, max, offset);
// Values 0 and 1 retain the wire representation of the old chain flags.
variants!(wt::WheelAxis { 0 => Contain, 1 => Scroll, 2 => PassThrough, 3 => Block });
fields!(wt::ScrollNode, key, parent, transform, container, state, wheel);
fields!(wt::PropertyTree, transforms, clips, effects, scrolls);
variants!(wt::SceneResource { 0 => Image(image), 1 => Svg(svg), 2 => Surface(surface) });
fields!(wt::ResourceGenRef, resource, gen);
fields!(wt::Plane3d, matrix, bounds, backface_hidden, items);
fields!(wt::PaintPlan3d, clip, planes);

impl Wire for wt::PaintBlock {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.block_id.put(out)?;
        self.stacking_owner.put(out)?;
        self.property.put(out)?;
        self.local_bounds.put(out)?;
        self.items.put(out)?;
        self.text.put(out)?;
        self.fonts.put(out)?;
        self.resource_gens.put(out)?;
        self.subplan_3d.put(out)
    }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        // A block sits behind its own allocation, which no list of blocks pays for.
        input.charge(std::mem::size_of::<Self>())?;
        Ok(Self {
            block_id: Wire::get(input)?, stacking_owner: Wire::get(input)?, property: Wire::get(input)?,
            local_bounds: Wire::get(input)?, items: Wire::get(input)?, text: Wire::get(input)?, fonts: Wire::get(input)?,
            resource_gens: Wire::get(input)?, subplan_3d: Wire::get(input)?,
        })
    }
}

variants!(wt::WheelHandling { 0 => Cancelable, 1 => Observed, 2 => SiteScroll });
fields!(wt::WheelRegion, rect, property, handling);
fields!(wt::scene::EmbeddedSurfacePlacement, surface_id, frame_id, content_rect, clip_radii, property, block, hit_test_exempt);
fields!(wt::ScrollportCoverage, key, covered);
variants!(wt::ScrollTrack { 0 => Auto, 1 => Always, 2 => Never });
fields!(wt::Scrollbars, tracks, thickness, colors, left, gutters, reversed);
fields!(wt::Scene, viewport, dpi, background, scrollbars, blocks, property_tree, wheel_regions, embedded_surfaces, anim_tracks,
    paint_coverage);
variants!(wt::BlockSpliceOp { 0 => KeepBlock(block), 1 => ReplaceRange { start, end, blocks } });
variants!(wt::SceneDelta {
    0 => Full(scene),
    1 => PropertiesOnly { transform_updates, clip_updates, effect_updates, scroll_updates, anim_tracks },
    2 => PatchBlocks { property_tree, ops, wheel_regions, embedded_surfaces, anim_tracks, paint_coverage },
});
fields!(wt::SceneCommit, placement_id, doc_incarnation, nav_epoch, surface_id, base_scene_rev, new_scene_rev, resource_rev,
    render_cycle, ack_scroll_seq, ack_wheel_seq, scroll_epoch, delta);
fields!(wt::ScrollSync, key, offset, seq);
fields!(wt::SyncScrolls, placement_id, doc_incarnation, nav_epoch, scroll_epoch, scroll_seq, updates);

#[test]
fn renderer_init_roundtrips_codec_and_gpu_capabilities() {
    let mut init = RendererInitConfig::default();
    init.media_capabilities.vp9 = wt::media::CodecCapability {
        supported: true, hardware: true, max_width: 3840, max_height: 2160, ten_bit: true,
    };
    init.media_capabilities.opus = true;
    init.gpu_init = Some(wt::gpu::GpuInitInfo {
        adapter_info: wt::SanitizedAdapterInfo { vendor: "amd", architecture: "hal-vulkan", ..Default::default() },
        limits: wt::GpuLimits { max_buffer_size: 1 << 34, max_compute_workgroup_size: [32, 16, 8], ..Default::default() },
        supports_shader_f16: true, blends_float32: false,
    });
    let bytes = encode_renderer_init(&init).unwrap();
    let decoded = decode_renderer_init(&bytes).unwrap();
    assert_eq!(RuntimeConfig::from_renderer_init(decoded).renderer_init(), init);
    assert!(decode_renderer_init(&bytes[..bytes.len() - 1]).is_err());
    assert_eq!(bytes[1], SITE_WIRE_VERSION);
    init.media_capabilities.vp8 = wt::media::CodecCapability {
        supported: true, hardware: false, max_width: 1920, max_height: 1080, ten_bit: false,
    };
    let extended = encode_renderer_init(&init).unwrap();
    assert_eq!(extended[1], RENDERER_INIT_WIRE_VERSION);
    assert_eq!(decode_renderer_init(&extended).unwrap(), init);
    assert!(decode_renderer_init(&extended[..bytes.len()]).is_err());
}
