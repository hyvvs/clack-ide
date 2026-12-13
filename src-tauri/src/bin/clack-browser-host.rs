//! Confined Windows WebView2 host for TF4 native brokered sessions.
//! The acceptance-only fixture is behind tf-browser-isolation-acceptance; the
//! production launch path has no fixture loopback or direct-network grant.
//! Build with --features tf-browser-native-runtime --bin clack-browser-host.
//! The acceptance launcher must create a fresh case root and supply a listener.
//! Isolated mode requires an AppContainer token with zero capabilities.
//! Positive-control mode renders identical HTML with the ordinary caller token.
//! Both modes permit network references ONLY to the loopback fixture listener.

#[cfg(not(windows))]
fn main() {
    eprintln!("clack-browser-host is Windows acceptance-only");
    std::process::exit(1);
}

#[cfg(windows)]
mod host {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashSet};
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::mem::{size_of, zeroed};
    use std::os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle},
    };
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tauri::{webview::PageLoadEvent, Manager, WebviewUrl, WebviewWindowBuilder};
    use webview2_com::{
        take_pwstr, BrowserProcessExitedEventHandler, CallDevToolsProtocolMethodCompletedHandler,
        DownloadStartingEventHandler, ExecuteScriptCompletedHandler,
        Microsoft::Web::WebView2::Win32::*, NavigationStartingEventHandler,
        NewWindowRequestedEventHandler, PermissionRequestedEventHandler, ProcessFailedEventHandler,
        WebResourceRequestedEventHandler,
    };
    use windows::{
        core::{Interface, HSTRING, PWSTR},
        Win32::UI::Shell::SHCreateMemStream,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
        HLOCAL, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenAppContainerSid, TokenCapabilities, TokenIsAppContainer,
        TOKEN_APPCONTAINER_INFORMATION, TOKEN_GROUPS, TOKEN_QUERY,
    };
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const WATCHDOG: Duration = Duration::from_secs(16);
    const PRODUCTION_SESSION_LIMIT: Duration = Duration::from_secs(600);
    // Fixture-only parent OS-role acknowledgement, not a browser authority.
    const PHASE_A_OS_BROWSER_ACK_FILE: &str = "parent-os-browser-proven.ack";
    const PHASE_A_OS_BROWSER_ACK_BYTES: &[u8] = b"independent-os-browser-token-job-proven\n";
    const PHASE_A_DEPENDENT_ACK_FILE: &str = "parent-fault-arm.ack";
    const PHASE_A_DEPENDENT_ACK_BYTES: &[u8] =
        b"independent-live-browser-renderer-and-native-dependent-request-proven\n";
    const RENDER_MARKER: &str = "clack-renderer-js-";
    const STARTUP_LOG_LIMIT: usize = 32 * 1024;
    const STARTUP_FIELD_LIMIT: usize = 384;
    const BROKER_FRAME_LIMIT: usize = 128 * 1024;
    const BROKER_QUEUE_LIMIT: usize = 32;
    // The parent has a bounded TF3 fetch; a dead parent or missing reply must
    // not leave a pending COM deferral blocked until process teardown.
    const BROKER_REPLY_DEADLINE: Duration = Duration::from_secs(9);
    const BROKER_FAULT_DEADLINE: Duration = Duration::from_millis(900);
    const SEMANTIC_MAX_VISITS: u32 = 512;
    const SEMANTIC_MAX_ELEMENTS: usize = 64;
    const SEMANTIC_MAX_LABEL_CHARS: usize = 200;
    const SEMANTIC_MAX_TEXT_BYTES: usize = 32 * 1024;
    const SEMANTIC_MAX_JSON_BYTES: usize = 64 * 1024;
    const PRODUCTION_DOM_MAX_VISITS: u32 = 256;
    const PRODUCTION_DOM_MAX_ELEMENTS: usize = 48;
    const PRODUCTION_DOM_FRAME_LIMIT: usize = 16 * 1024;
    const PRODUCTION_DOM_MAX_REQUESTS: u64 = 16;
    const PRODUCTION_DOM_MAX_CHECKS: u64 = 256;
    const PRODUCTION_DOM_DEADLINE: Duration = Duration::from_secs(3);
    const PRODUCTION_POPUP_LIFETIME: Duration = Duration::from_secs(30);
    // A full-page unbounded image or CDP data URL must NEVER cross the pipe.
    // This is a small native viewport PNG evidence capture, not a PDF/export.
    const PRODUCTION_SCREENSHOT_BYTES_LIMIT: usize = 64 * 1024;
    const PRODUCTION_SCREENSHOT_CDP_LIMIT: usize = 96 * 1024;
    // A control turn is a scheduling lease, NOT an action approval. The broker
    // worker alone holds both pipe handles and never forwards a GET while a
    // host-issued turn is outstanding.
    const PRODUCTION_CONTROL_TURN_POLL: Duration = Duration::from_millis(250);
    // This script carries NO open page-derived strings. Even an innocuous
    // accessible name can contain a password or session token; only fixed
    // tag roles, normalized allowlisted control types and closed booleans are
    // returned. No labels, text, arbitrary attributes, href, field values or
    // URL are read or serialized. Browser page JavaScript stays disabled for
    // remote pages; only this compiled-in COM observation can run.
    const PRODUCTION_DOM_JS: &str = r#"(() => {
      'use strict';
      const result = { version: 2, visited: 0, truncated: false,
        omittedFields: 0, elements: [] };
      if (!document.body) return result;
      const roles = Object.freeze({
        MAIN: 'main', NAV: 'navigation', ARTICLE: 'article',
        H1: 'heading', H2: 'heading', H3: 'heading',
        H4: 'heading', H5: 'heading', H6: 'heading',
        A: 'link', BUTTON: 'button', IMG: 'image',
        P: 'paragraph', LI: 'listitem', FORM: 'form',
        INPUT: 'input', SELECT: 'select', TEXTAREA: 'textbox',
        OPTION: 'option', LABEL: 'label'
      });
      const inputTypes = Object.freeze({
        text: true, email: true, tel: true, search: true,
        number: true, checkbox: true, radio: true,
        button: true, submit: true, reset: true,
        date: true, time: true, month: true, week: true,
        color: true, range: true
      });
      const buttonTypes = Object.freeze({
        button: true, submit: true, reset: true
      });
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
      let node = walker.currentNode;
      while (node && result.visited < 256) {
        ++result.visited;
        const tag = node.tagName;
        // Discard entire editable subtrees and all non-allowlisted INPUT
        // types (including sensitive/credential, hidden and file controls).
        // .type is the browser-normalized control enum, never a raw attribute.
        let controlType = null;
        if (node.isContentEditable) {
          ++result.omittedFields;
          result.truncated = true;
          node = walker.nextSibling();
          continue;
        }
        if (tag === 'INPUT') {
          const kind = node.type;
          if (!Object.prototype.hasOwnProperty.call(inputTypes, kind)) {
            ++result.omittedFields;
            result.truncated = true;
            node = walker.nextSibling();
            continue;
          }
          controlType = kind;
        } else if (tag === 'SELECT') {
          controlType = 'select';
        } else if (tag === 'TEXTAREA') {
          controlType = 'textarea';
        } else if (tag === 'BUTTON') {
          const kind = node.type;
          if (!Object.prototype.hasOwnProperty.call(buttonTypes, kind)) {
            ++result.omittedFields;
            result.truncated = true;
            node = walker.nextSibling();
            continue;
          }
          controlType = kind;
        } else if (tag === 'LABEL' && node.control
                   && node.control.tagName === 'INPUT'
                   && !Object.prototype.hasOwnProperty.call(
                     inputTypes, node.control.type)) {
          // An associated sensitive INPUT also hides its LABEL subtree.
          ++result.omittedFields;
          result.truncated = true;
          node = walker.nextSibling();
          continue;
        }
        const role = tag === 'INPUT'
          ? (controlType === 'checkbox' ? 'checkbox' :
             controlType === 'radio' ? 'radio' : 'input')
          : roles[tag];
        if (role) {
          if (result.elements.length === 48) {
            result.truncated = true;
            break;
          }
          let depth = 0, parent = node.parentElement;
          while (parent && parent !== document.body && depth < 16) {
            ++depth;
            parent = parent.parentElement;
          }
          const level = role === 'heading' ? Number(tag[1]) : null;
          // A conservative visibility check is bounded by the same 16-level
          // structural depth. No CSS string escapes as output.
          let visible = node.getClientRects().length > 0, ancestor = node;
          for (let i = 0; visible && ancestor && i <= 16; ++i) {
            const style = window.getComputedStyle(ancestor);
            if (ancestor.hidden || style.display === 'none'
                || style.visibility !== 'visible'
                || !(Number(style.opacity) > 0)) visible = false;
            ancestor = ancestor.parentElement;
          }
          if (ancestor) visible = false;
          const enabled = !node.matches(':disabled');
          // Only the DOM's boolean constraint state is observable. Never
          // inspect the control's name, placeholder, value or validation text.
          const required = (tag === 'INPUT' || tag === 'SELECT'
            || tag === 'TEXTAREA') ? !!node.required : null;
          const checked = tag === 'INPUT' &&
            (controlType === 'checkbox' || controlType === 'radio')
            ? !!node.checked : null;
          const selected = tag === 'OPTION' ? !!node.selected : null;
          // This DOM property can hold arbitrary text, so compare it only
          // against the two literal booleans; never return the raw string.
          const expanded = node.ariaExpanded === 'true' ? true :
            node.ariaExpanded === 'false' ? false : null;
          result.elements.push({ index: result.visited, role, depth,
            headingLevel: level, visible, enabled, checked, selected,
            expanded, controlType, required });
        }
        node = walker.nextNode();
      }
      if (node) result.truncated = true;
      return result;
    })()"#;
    // Derive the native-only identity probe from the SAME bounded structural
    // walker. The only inserted data are exact DOM object references retained
    // inside an opaque DevTools object group; no node, selector, attribute,
    // text, object ID, or secret is serialized to the parent. Deriving it from
    // the snapshot walker prevents a second traversal with different indexing
    // or sensitive-control exclusions.
    #[cfg(test)]
    fn production_dom_identity_js() -> Result<String, &'static str> {
        production_dom_identity_js_with_baseline_probe(false)
    }

    fn production_dom_identity_js_with_baseline_probe(
        baseline_probe: bool,
    ) -> Result<String, &'static str> {
        const RESULT_START: &str =
            "      const result = { version: 2, visited: 0, truncated: false,";
        const ELEMENT_PUSH: &str =
            "          result.elements.push({ index: result.visited, role, depth,";
        const RESULT_RETURN: &str = "return result;";
        if PRODUCTION_DOM_JS.matches(RESULT_START).count() != 1
            || PRODUCTION_DOM_JS.matches(ELEMENT_PUSH).count() != 1
            || PRODUCTION_DOM_JS.matches(RESULT_RETURN).count() != 2
        {
            return Err("observation-identity-probe-invalid");
        }
        let script = PRODUCTION_DOM_JS.replacen(
            RESULT_START,
            concat!(
                "      const identityState = { changed: false, mutated: false, reason: null };\n",
                "      const identityNodes = [];\n",
                "      const identityReasons = [];\n",
                "      const identityLinks = [];\n",
                // Start observing before any bounded baseline walk/clone. The
                // callback runs at the renderer microtask checkpoint, after
                // this synchronous script has populated its exact Node slots
                // and installed the classifier below.
                "      let classify = () => {};\n",
                "      const identityObserver = new MutationObserver(records => classify(records));\n",
                "      identityObserver.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });\n",
                "      const originalBase = document.baseURI;\n",
                // Snapshot an opaque, bounded inert DOM clone. `isEqualNode`
                // compares all structural/text/attribute *values* in WebView2
                // without reading, serializing or exporting any page content.
                // No clone is ever inserted or exposed in the parent protocol.
                "      const boundedClone = (root, maxNodes) => {\n",
                "        if (!root) return null;\n",
                "        const allowed = (n) => n.nodeType === 1 ? n.attributes.length <= 32\n",
                "          : (n.nodeType === 3 || n.nodeType === 8) && n.length <= 8192;\n",
                "        if (!allowed(root)) return null;\n",
                "        const walker = document.createTreeWalker(root, NodeFilter.SHOW_ALL);\n",
                "        let visited = 1;\n",
                "        while (walker.nextNode()) if (++visited > maxNodes || !allowed(walker.currentNode)) return null;\n",
                "        return root.cloneNode(true);\n",
                "      };\n",
                "      const originalHead = document.head;\n",
                "      const headBaseline = boundedClone(originalHead, 256);\n",
                "      const headUnchanged = () => !!headBaseline && document.head === originalHead\n",
                "        && originalHead.isEqualNode(headBaseline);\n",
                "      const inertTags = new Set(['DIV','SPAN','P','LI','UL','OL','SECTION',\n",
                "        'ARTICLE','MAIN','NAV','HEADER','FOOTER','ASIDE','H1','H2','H3',\n",
                "        'H4','H5','H6','TIME','B','I','EM','STRONG','SMALL','BR','HR','CODE','PRE']);\n",
                "      const inertElement = (n) => n && n.nodeType === 1 &&\n",
                "        n.namespaceURI === 'http://www.w3.org/1999/xhtml' && inertTags.has(n.tagName);\n",
                "      const inertAttribute = (name) => name === 'class' || name === 'id' ||\n",
                "        (typeof name === 'string' && name.startsWith('data-'));\n",
                // Verify security-relevant BODY nodes independently from
                // MutationObserver, while allowing genuinely inert text and
                // markup to be added elsewhere. Crucially this detects new
                // FORM/STYLE/SCRIPT/interactive nodes even if page scripts
                // are disabled and the observer callback has not fired.
                "      const securitySnapshot = () => {\n",
                "        if (!document.body) return null;\n",
                "        const walk = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);\n",
                "        let visited = 0; const elements = [];\n",
                "        while (walk.nextNode()) {\n",
                "          if (++visited > 512) return null;\n",
                "          const n = walk.currentNode;\n",
                "          if (n.attributes.length > 32) return null;\n",
                "          let relevant = !inertElement(n);\n",
                "          for (const a of n.attributes) {\n",
                "            if (a.namespaceURI || !inertAttribute(a.name)) relevant = true;\n",
                "          }\n",
                "          if (!relevant) continue;\n",
                "          if (elements.length >= 128) return null;\n",
                "          const attrs = [];\n",
                "          for (const a of n.attributes) {\n",
                "            if (a.name.length > 128) return null;\n",
                "            attrs.push(a.cloneNode(false));\n",
                "          }\n",
                "          elements.push({node:n,attrs});\n",
                "        }\n",
                "        return {body:document.body,elements};\n",
                "      };\n",
                "      const securityBaseline = securitySnapshot();\n",
                "      const securityUnchanged = () => {\n",
                "        const now = securitySnapshot();\n",
                "        if (!now || !securityBaseline || now.body !== securityBaseline.body ||\n",
                "            now.elements.length !== securityBaseline.elements.length) return false;\n",
                "        for (let i=0;i<now.elements.length;++i) {\n",
                "          const a=now.elements[i],b=securityBaseline.elements[i];\n",
                "          if (a.node !== b.node || a.attrs.length !== b.attrs.length) return false;\n",
                "          for (let j=0;j<a.attrs.length;++j) {\n",
                "            const x=a.attrs[j],y=b.attrs[j];\n",
                "            if (!x.isEqualNode(y)) return false;\n",
                "          }\n",
                "        }\n",
                "        return true;\n",
                "      };\n",
                "      const safeTree = (root, budget) => {\n",
                "        let n = root;\n",
                "        while (n) {\n",
                "          if (--budget.left < 0) return false;\n",
                "          if (n.nodeType === 1) {\n",
                "            if (!inertElement(n) || n.attributes.length > 32) return false;\n",
                "            for (const a of n.attributes) if (a.namespaceURI || !inertAttribute(a.name)) return false;\n",
                "          } else if (n.nodeType !== 3 && n.nodeType !== 8) return false;\n",
                "          if (n.firstChild) { n = n.firstChild; continue; }\n",
                "          while (n !== root && !n.nextSibling) n = n.parentNode;\n",
                "          if (n === root) break;\n",
                "          n = n.nextSibling;\n",
                "        }\n",
                "        return true;\n",
                "      };\n",
                "      const rememberLink = (n) => {\n",
                "        if (n.tagName !== 'A' || !n.hasAttribute('href')) return null;\n",
                "        const ancestors = [];\n",
                "        for (let p = n; p && p !== document; p = p.parentNode) {\n",
                "          if (ancestors.length >= 18) return null;\n",
                "          ancestors.push(p);\n",
                "        }\n",
                "        const href = n.href;\n",
                "        const clone = boundedClone(n, 64);\n",
                "        if (href.length > 2048 || !clone) return null;\n",
                "        const ancestorAttrs = [];\n",
                "        for (const p of ancestors) {\n",
                "          if (p.attributes.length > 32) return null;\n",
                "          ancestorAttrs.push(Array.from(p.attributes, a => a.cloneNode(false)));\n",
                "        }\n",
                "        return { ancestors, ancestorAttrs, href, clone };\n",
                "      };\n",
                "      classify = (records) => {\n",
                "        if (!records.length) return;\n",
                "        identityState.mutated = true;\n",
                "        if (identityState.changed || identityState.reason) return;\n",
                "        if (records.length > 256) { identityState.reason = 'mutation-bounds'; return; }\n",
                "        const budget = { left: 256 };\n",
                "        for (const record of records) {\n",
                "          const target = record.target;\n",
                "          if (!target || !document.body || !document.body.contains(target)) {\n",
                "            identityState.reason = 'security-context'; return;\n",
                "          }\n",
                "          if (record.type === 'childList' &&\n",
                "              record.addedNodes.length + record.removedNodes.length > 256) {\n",
                "            identityState.reason = 'mutation-bounds'; return;\n",
                "          }\n",
                "          for (let i = 0; i < identityNodes.length; ++i) {\n",
                "            const n = identityNodes[i];\n",
                "            const link = identityLinks[i];\n",
                "            if (!link || identityReasons[i]) continue;\n",
                "            if (!n.isConnected || n.ownerDocument !== document) identityReasons[i] = 'detached';\n",
                "            else if (n.contains(target)) {\n",
                "              identityReasons[i] = target === n && record.attributeName === 'href'\n",
                "                ? 'href-changed' : 'target-changed';\n",
                "            } else if (record.type !== 'childList' &&\n",
                "                (link.ancestors.includes(target) || target.contains(n))) {\n",
                "              identityReasons[i] = 'ancestor-changed';\n",
                "            } else if (record.type === 'childList') {\n",
                "              for (const roots of [record.addedNodes, record.removedNodes]) {\n",
                "                for (const root of roots) {\n",
                "                  if (link.ancestors.includes(root) || root.contains(n) || n.contains(root))\n",
                "                    identityReasons[i] = 'ancestor-changed';\n",
                "                }\n",
                "              }\n",
                "            }\n",
                "          }\n",
                "          // Only ordinary text/markup changes can be unrelated. Anything\n",
                "          // capable of changing document-wide navigation or execution\n",
                "          // context (BASE, STYLE, SCRIPT, foreign/custom elements, etc.)\n",
                "          // is a global denial, even if it is later removed.\n",
                "          let safe = false;\n",
                "          if (record.type === 'characterData') {\n",
                "            safe = inertElement(target.parentElement) ||\n",
                "              (target.parentElement && target.parentElement.tagName === 'A');\n",
                "          } else if (record.type === 'attributes') {\n",
                "            safe = !record.attributeNamespace &&\n",
                "              (inertElement(target) && inertAttribute(record.attributeName) ||\n",
                "               target.tagName === 'A' && ['href','target','ping','download',\n",
                "                 'rel','referrerpolicy','class'].includes(record.attributeName));\n",
                "          } else if (record.type === 'childList') {\n",
                "            safe = target === document.body || inertElement(target) || target.tagName === 'A';\n",
                "            for (const roots of [record.addedNodes, record.removedNodes])\n",
                "              for (const root of roots) if (!safeTree(root, budget)) safe = false;\n",
                "          }\n",
                "          if (!safe) { identityState.reason = 'security-context'; return; }\n",
                "        }\n",
                "      };\n",
                "      const check = (slot) => {\n",
                "        classify(identityObserver.takeRecords());\n",
                "        if (identityState.changed) return 'observation-consumed';\n",
                "        const n = identityNodes[slot];\n",
                "        if (!n || !n.isConnected || n.ownerDocument !== document) return 'detached';\n",
                "        if (identityReasons[slot]) return identityReasons[slot];\n",
                "        if (identityState.reason) return identityState.reason;\n",
                "        if (!headUnchanged()) return 'security-context';\n",
                "        const link = identityLinks[slot];\n",
                "        if (n.tagName === 'A' && !link) return 'security-context';\n",
                "        if (identityState.mutated && !link) return 'document-changed';\n",
                "        if (n.isContentEditable) return 'security-context';\n",
                "        if (link) {\n",
                "          if (document.baseURI !== originalBase) return 'security-context';\n",
                "          if (!n.hasAttribute('href') || n.href !== link.href) return 'href-changed';\n",
                "          if (!n.isEqualNode(link.clone)) return 'target-changed';\n",
                "          let p = n;\n",
                "          for (let i=0;i<link.ancestors.length;++i) {\n",
                "            const ancestor = link.ancestors[i];\n",
                "            if (p !== ancestor) return 'ancestor-changed';\n",
                "            const attrs = link.ancestorAttrs[i];\n",
                "            if (p.attributes.length !== attrs.length) return 'ancestor-changed';\n",
                "            for (let j=0;j<attrs.length;++j)\n",
                "              if (!p.attributes[j].isEqualNode(attrs[j])) return 'ancestor-changed';\n",
                "            if (p.inert || p.isContentEditable) return 'security-context';\n",
                "            if (p.hidden) return 'ancestor-changed';\n",
                "            if (p.nodeType === 1) {\n",
                "              const style = window.getComputedStyle(p);\n",
                "              if (style.display === 'none' || style.visibility !== 'visible'\n",
                "                  || !(Number(style.opacity) > 0)) return 'security-context';\n",
                "            }\n",
                "            p = p.parentNode;\n",
                "          }\n",
                "          if (p !== document) return 'ancestor-changed';\n",
                "          if (!n.getClientRects().length) return 'security-context';\n",
                "        }\n",
                "        if (!securityUnchanged()) return 'security-context';\n",
                "        return null;\n",
                "      };\n",
                "      const result = { version: 2, visited: 0, truncated: false,"
            ),
            1,
        );
        let script = script.replacen(
            ELEMENT_PUSH,
            concat!(
                "          identityNodes.push(node);\n",
                "          identityLinks.push(rememberLink(node));\n",
                "          result.elements.push({ index: result.visited, role, depth,"
            ),
            1,
        );
        let script = script.replace(
            RESULT_RETURN,
            "return { result, nodes: identityNodes, observer: identityObserver, state: identityState, check };",
        );
        if baseline_probe {
            #[cfg(not(debug_assertions))]
            return Err("observation-debug-probe-unavailable");
            #[cfg(debug_assertions)]
            {
                // Deliberately mutate and restore an inert head attribute during
                // the synchronous baseline capture. The final DOM is identical,
                // so only the observer's queued records can reject this read.
                // No caller-provided script, selector or page data is involved.
                const INSERT_AFTER: &str =
                    "      const originalBase = document.baseURI;\n";
                const INJECTION: &str = concat!(
                    "      const originalBase = document.baseURI;\n",
                    "      const baselineProbeHead = document.head;\n",
                    "      if (location.href !== 'https://127.0.0.1/' || !baselineProbeHead) throw Error('fixture-only');\n",
                    "      baselineProbeHead.setAttribute('data-clack-baseline-probe', '1');\n",
                    "      baselineProbeHead.removeAttribute('data-clack-baseline-probe');\n",
                );
                if script.matches(INSERT_AFTER).count() != 1 {
                    return Err("observation-identity-probe-invalid");
                }
                return Ok(script.replacen(INSERT_AFTER, INJECTION, 1));
            }
        }
        Ok(script)
    }

    // Both are fixed, host-authored CDP functions. They run only against the
    // object returned by the single bounded walk above, never against a CSS
    // selector or a newly discovered node at the same tree position.
    // takeRecords() drains pending records: latch the stale bit BEFORE any
    // return so a rejected first check cannot become valid on a second check.
    const DOM_CAPTURE_READ_JS: &str = "function() { if (this.observer.takeRecords().length) this.state.changed = true; if (this.state.changed || this.state.mutated) return null; return { snapshot: this.result, nodeCount: this.nodes.length }; }";
    #[cfg(debug_assertions)]
    const DOM_BASELINE_RACE_READ_JS: &str = r#"function() {
      const records = this.observer.takeRecords();
      const observed = records.length > 0 || this.state.mutated;
      if (records.length) this.state.changed = true;
      const firstDenied = this.state.changed || this.state.mutated;
      // A second read has no queued records. Denial must remain latched.
      const secondDenied = this.observer.takeRecords().length > 0
        || this.state.changed || this.state.mutated;
      return { observed: !!observed, firstDenied: !!firstDenied,
        secondDenied: !!secondDenied };
    }"#;
    const DOM_NODE_RECHECK_JS: &str = "function(slot) { if (this.check(slot)) return null; const node = this.nodes[slot]; return node && node.isConnected && node.ownerDocument === document ? node : null; }";
    // Host-authored exact-node DOM activation. In one renderer invocation,
    // validate the retained Node, consume the observation BEFORE activation,
    // and dispatch at most one HTMLElement.click(). This is a programmatic
    // DOM activation, NOT a trusted hardware pointer event or effect proof.
    // Caller-provided JS, selectors, element strings and retries are absent.
    const DOM_EXACT_CLICK_JS: &str = r#"function(slot, approvedDestination) {
      const denied = (reason) => ({dispatched:false,targetHref:null,staleReason:reason});
      const failed = this.check(slot);
      if (failed) {
        const reason = ({'observation-consumed':'snapshot-changed',
          'detached':'node-detached', 'target-changed':'node-changed',
          'ancestor-changed':'node-changed', 'href-changed':'destination-changed',
          'security-context':'mutation-observed', 'mutation-bounds':'mutation-observed',
          'document-changed':'mutation-observed'})[failed] || 'recheck-rejected';
        return denied(reason);
      }
      const node = this.nodes[slot];
      if (!node || !node.isConnected || node.ownerDocument !== document
          || node.tagName !== 'A' || node.disabled === true
          || !node.getClientRects().length) return denied('recheck-rejected');
      // Security validation MUST precede click(), not merely validate its
      // returned targetHref after a navigation, ping, popup or download.
      // Inspect this exact retained anchor only, never resolve a replacement
      // by a selector or visit index.
      if (node.hasAttribute('download') || node.hasAttribute('ping')
          || (node.target !== '' && node.target.toLowerCase() !== '_self'))
        return denied('recheck-rejected');
      // An implicit <base target="_blank"> can change the target even when
      // this exact anchor has no target attribute. Check the bounded head
      // chain without selecting or replacing the retained action node.
      if (node.target === '') {
        let headNode = document.head && document.head.firstElementChild;
        let headVisits = 0;
        while (headNode && headVisits++ < 128) {
          if (headNode.tagName === 'BASE' && headNode.hasAttribute('target'))
            return denied('destination-changed');
          headNode = headNode.nextElementSibling;
        }
        if (headNode) return denied('recheck-rejected');
      }
      const targetHref = node.href;
      if (!targetHref || targetHref.length > 2048
          || targetHref.includes('?') || targetHref.includes('#')
          || typeof approvedDestination !== 'string'
          || approvedDestination !== targetHref)
        return denied('destination-changed');
      const destination = new URL(targetHref);
      const source = new URL(document.location.href);
      if (source.protocol !== 'https:' || destination.protocol !== 'https:'
          || destination.origin !== source.origin || destination.port !== ''
          || source.port !== '' || destination.username !== ''
          || destination.password !== '' || destination.href === source.href)
        return denied('destination-changed');
      this.state.changed = true;
      node.click();
      return {dispatched:true,targetHref};
    }"#;
    // A separate, strictly READ-ONLY pre-consent capture of the intended
    // destination of the ORIGINAL retained link. This is never a selector,
    // authorization, click, navigation or network request. The later actual
    // activation must independently revalidate this same Node and href.
    const DOM_EXACT_LINK_CAPTURE_JS: &str = r#"function(slot) {
      if (this.check(slot)) return null;
      const node = this.nodes[slot];
      if (!node || !node.isConnected || node.ownerDocument !== document ||
          node.tagName !== 'A' || node.disabled === true ||
          !node.getClientRects().length || node.hasAttribute('download') ||
          node.hasAttribute('ping') ||
          (node.target !== '' && node.target.toLowerCase() !== '_self')) return null;
      if (node.target === '') {
        let headNode = document.head && document.head.firstElementChild;
        let headVisits = 0;
        while (headNode && headVisits++ < 128) {
          if (headNode.tagName === 'BASE' && headNode.hasAttribute('target')) return null;
          headNode = headNode.nextElementSibling;
        }
        if (headNode) return null;
      }
      const href = node.href;
      if (!href || href.length > 2048 || href.includes('?') || href.includes('#')) return null;
      const destination = new URL(href), source = new URL(document.location.href);
      if (source.protocol !== 'https:' || destination.protocol !== 'https:' ||
          destination.origin !== source.origin || destination.port !== '' ||
          source.port !== '' || destination.username !== '' ||
          destination.password !== '' || destination.href !== href ||
          destination.href === source.href) return null;
      return {destination:href};
    }"#;
    // A SEPARATELY approved original-node gesture can ask WebView2 for a
    // new window, but NewWindowRequested is always synchronously vetoed.
    // This cannot create any network grant, browser window or inherited UDF.
    // Only OpenRequestedPopup may later consume the captured native intent
    // after its own independent central authorization and TF3 re-policy.
    const DOM_EXACT_POPUP_CLICK_JS: &str = r#"function(slot) {
      const denied = (reason) => ({dispatched:false,targetHref:null,staleReason:reason});
      if (this.observer.takeRecords().length) this.state.changed = true;
      if (this.state.changed || this.state.mutated) return denied('mutation-observed');
      const node = this.nodes[slot];
      if (!node || !node.isConnected || node.ownerDocument !== document
          || node.tagName !== 'A' || node.disabled === true
          || !node.getClientRects().length
          || !node.hasAttribute('target')
          || node.getAttribute('target').toLowerCase() !== '_blank'
          || node.hasAttribute('download') || node.hasAttribute('ping'))
        return denied('recheck-rejected');
      const targetHref = node.href;
      if (!targetHref || targetHref.length > 2048
          || targetHref.includes('?') || targetHref.includes('#'))
        return denied('destination-changed');
      const destination = new URL(targetHref);
      const source = new URL(document.location.href);
      if (source.protocol !== 'https:' || destination.protocol !== 'https:'
          || source.port !== '' || destination.port !== ''
          || destination.username !== '' || destination.password !== ''
          || destination.pathname !== '/' || destination.search !== ''
          || destination.hash !== '' || destination.href !== targetHref)
        return denied('destination-changed');
      this.state.changed = true;
      node.click();
      return {dispatched:true,targetHref};
    }"#;
    // Native-only fixed-function form and scroll operations, never model JS.
    // Each action operates on exactly the retained Node(s) from one bounded
    // capture; a mutation, a detached node, or a changed parent relation
    // denies the effect. The stale bit is set BEFORE any write or DOM event.
    // The only extra result is an exact retained-node postcondition BOOLEAN.
    // Neither the input value, selected option, DOM content nor attributes
    // leave the renderer. A false/absent postcondition after dispatch is
    // UNKNOWN, never a denial or safe retry.
    const DOM_EXACT_CONTROL_ACTION_JS: &str = r#"function(slot, action, text, optionSlot, deltaY) {
      if (this.observer.takeRecords().length) this.state.changed = true;
      if (this.state.changed || this.state.mutated) return {dispatched:false};
      const node = this.nodes[slot];
      if (!node || !node.isConnected || node.ownerDocument !== document
          || node.isContentEditable || !node.getClientRects().length
          || node.matches(':disabled')) return {dispatched:false};
      if (action === 'type' || action === 'clear') {
        const textTarget = node.tagName === 'TEXTAREA' ||
          (node.tagName === 'INPUT' &&
            (node.type === 'text' || node.type === 'email' ||
             node.type === 'tel' || node.type === 'search'));
        if (!textTarget || node.readOnly) return {dispatched:false};
        if (action === 'type' && (typeof text !== 'string' || !text.length
            || text.length > 256)) return {dispatched:false};
        this.state.changed = true;
        node.value = action === 'clear' ? '' : text;
        node.dispatchEvent(new Event('input', {bubbles:true}));
        return {dispatched:true, observed:node.isConnected &&
          node.ownerDocument === document &&
          node.value === (action === 'clear' ? '' : text)};
      }
      if (action === 'select') {
        if (node.tagName !== 'SELECT' || !Number.isInteger(optionSlot))
          return {dispatched:false};
        const option = this.nodes[optionSlot];
        if (!option || option.tagName !== 'OPTION' || !option.isConnected
            || option.ownerDocument !== document || option.parentElement !== node
            || option.disabled) return {dispatched:false};
        this.state.changed = true;
        option.selected = true;
        node.dispatchEvent(new Event('input', {bubbles:true}));
        node.dispatchEvent(new Event('change', {bubbles:true}));
        return {dispatched:true, observed:node.isConnected &&
          option.isConnected && option.parentElement === node &&
          option.selected && node.value === option.value};
      }
      if (action === 'check' || action === 'uncheck') {
        if (node.tagName !== 'INPUT' || node.type !== 'checkbox')
          return {dispatched:false};
        this.state.changed = true;
        node.checked = action === 'check';
        node.dispatchEvent(new Event('input', {bubbles:true}));
        node.dispatchEvent(new Event('change', {bubbles:true}));
        return {dispatched:true, observed:node.isConnected &&
          node.ownerDocument === document &&
          node.checked === (action === 'check')};
      }
      if (action === 'scroll') {
        if (deltaY !== -120 && deltaY !== 120) return {dispatched:false};
        const overflow = window.getComputedStyle(node).overflowY;
        if ((overflow !== 'auto' && overflow !== 'scroll')
            || node.scrollHeight <= node.clientHeight) return {dispatched:false};
        const before = node.scrollTop;
        this.state.changed = true;
        this.state.scrollBefore = before;
        this.state.scrollSlot = slot;
        node.scrollBy(0, deltaY);
        return {dispatched:true, observed:node.isConnected &&
          node.ownerDocument === document &&
          (deltaY > 0 ? node.scrollTop > before : node.scrollTop < before)};
      }
      return {dispatched:false};
    }"#;
    // A SECOND WebView2 COM Runtime.callFunctionOn, after the first native
    // mutation callback, observes the SAME original retained Node and exact
    // approved parameters. It cannot select a replacement or return values.
    // This proves only local DOM postcondition, not any remote business effect.
    const DOM_EXACT_CONTROL_POSTCONDITION_JS: &str = r#"function(slot, action, text, optionSlot, deltaY) {
      if (!this.state.changed || this.state.mutated || this.observer.takeRecords().length) return false;
      const node = this.nodes[slot];
      if (!node || !node.isConnected || node.ownerDocument !== document ||
          node.isContentEditable || node.matches(':disabled')) return false;
      if (action === 'type' || action === 'clear') {
        if (node.readOnly || !(node.tagName === 'TEXTAREA' ||
            (node.tagName === 'INPUT' &&
             (node.type === 'text' || node.type === 'email' ||
              node.type === 'tel' || node.type === 'search')))) return false;
        return node.value === (action === 'clear' ? '' : text);
      }
      if (action === 'select') {
        if (node.tagName !== 'SELECT' || !Number.isInteger(optionSlot)) return false;
        const option = this.nodes[optionSlot];
        return !!option && option.isConnected && option.ownerDocument === document &&
          option.parentElement === node && !option.disabled &&
          option.selected && node.value === option.value;
      }
      if (action === 'check' || action === 'uncheck') {
        return node.tagName === 'INPUT' && node.type === 'checkbox' &&
          node.checked === (action === 'check');
      }
      if (action === 'scroll') {
        return (deltaY === -120 || deltaY === 120) &&
          this.state.scrollSlot === slot &&
          Number.isFinite(this.state.scrollBefore) &&
          (deltaY > 0 ? node.scrollTop > this.state.scrollBefore :
            node.scrollTop < this.state.scrollBefore);
      }
      return false;
    }"#;
    // Submit is deliberately VALIDATION-ONLY pending a separate, independently
    // approved brokered form/body/GET-write policy and physical server oracle.
    // Both submitter and FORM must be the exact originally retained nodes.
    // Even a queryless, empty-data GET might write on the remote server.
    // There is NO native submit/click dispatch in this fixed script; it may
    // only deny. Do not activate Submit by modifying a parent transport flag.
    const DOM_EXACT_SUBMIT_JS: &str = r#"function(slot, action, text, formSlot, deltaY) {
      if (this.observer.takeRecords().length) this.state.changed = true;
      if (this.state.changed || this.state.mutated || action !== 'submit' || text !== null
          || deltaY !== null || !Number.isInteger(formSlot))
        return {dispatched:false};
      const node = this.nodes[slot];
      const form = this.nodes[formSlot];
      if (!node || !form || node === form || !node.isConnected || !form.isConnected
          || node.ownerDocument !== document || form.ownerDocument !== document
          || form.tagName !== 'FORM' || node.isContentEditable
          || !node.getClientRects().length || node.matches(':disabled')
          || !((node.tagName === 'BUTTON' || node.tagName === 'INPUT')
               && node.type === 'submit') || node.form !== form)
        return {dispatched:false};
      if (node.hasAttribute('formaction') || node.hasAttribute('formmethod')
          || node.hasAttribute('formenctype') || node.hasAttribute('formtarget')
          || node.hasAttribute('formnovalidate') || form.hasAttribute('novalidate')
          || !form.hasAttribute('action') || form.method !== 'get'
          || form.enctype !== 'application/x-www-form-urlencoded'
          || form.target.toLowerCase() !== '_self')
        return {dispatched:false};
      // Do not read or forward ANY form field value/name. A form containing
      // more than its one unnamed submitter could serialize private data into
      // the GET URL. Such forms are inadmissible until separate body approval.
      if (form.elements.length !== 1 || form.elements[0] !== node
          || node.name !== '') return {dispatched:false};
      const targetHref = form.action;
      if (!targetHref || targetHref.length > 2048
          || targetHref.includes('?') || targetHref.includes('#'))
        return {dispatched:false};
      const destination = new URL(targetHref);
      const source = new URL(document.location.href);
      if (source.protocol !== 'https:' || destination.protocol !== 'https:'
          || destination.origin !== source.origin || destination.port !== ''
          || source.port !== '' || destination.username !== ''
          || destination.password !== '' || destination.href === source.href)
        return {dispatched:false};
      // No server request is admissible yet, including queryless GET.
      // A future effectful implementation requires new approved network-body
      // authority and independent post-action evidence, not this probe ACK.
      return {dispatched:false};
    }"#;
    // Private read-only preview for the ORIGINAL retained FORM and submitter.
    // Bounded, deterministic UTF-8 form-urlencoded successful controls. This
    // intentionally does NOT invoke FormData(form), submit(), or page script:
    // those may run arbitrary formdata/submit listeners before approval.
    // Retained original FORM and submitter, exact ordered body, and subsequent
    // recapture all travel solely over the sealed pipe to TF4's consent owner.
    // Unmodelled controls, secrets, external form owners and ambiguous browser
    // serialization fail closed; neither DOM values nor body enter snapshots.
    const DOM_EXACT_FORM_CAPTURE_JS: &str = r#"function(slot, formSlot) {
      if (this.observer.takeRecords().length) this.state.changed = true;
      if (this.state.changed || this.state.mutated) return null;
      const node = this.nodes[slot], form = this.nodes[formSlot];
      if (!node || !form || node === form ||
          !node.isConnected || !form.isConnected ||
          node.ownerDocument !== document || form.ownerDocument !== document ||
          form.tagName !== 'FORM' || node.form !== form || !form.contains(node) ||
          node.isContentEditable || form.isContentEditable ||
          !node.getClientRects().length || node.matches(':disabled') ||
          !((node.tagName === 'BUTTON' || node.tagName === 'INPUT') && node.type === 'submit') ||
          node.hasAttribute('formaction') ||
          node.hasAttribute('formmethod') || node.hasAttribute('formenctype') ||
          node.hasAttribute('formtarget') || node.hasAttribute('formnovalidate') ||
          form.hasAttribute('novalidate') || !form.hasAttribute('action') ||
          form.method !== 'post' || form.enctype !== 'application/x-www-form-urlencoded' ||
          form.target.toLowerCase() !== '_self' ||
          form.elements.length < 2 || form.elements.length > 17 ||
          document.characterSet.toLowerCase() !== 'utf-8' ||
          (form.acceptCharset && form.acceptCharset.trim().toLowerCase() !== 'utf-8')) return null;
      const targetHref = form.action;
      if (!targetHref || targetHref.length > 2048 || targetHref.includes('?') ||
          targetHref.includes('#')) return null;
      const destination = new URL(targetHref), source = new URL(document.location.href);
      if (source.protocol !== 'https:' || destination.protocol !== 'https:' ||
          destination.origin !== source.origin || destination.port !== '' ||
          source.port !== '' || destination.username !== '' || destination.password !== '' ||
          destination.href === source.href) return null;
      const params = new URLSearchParams();
      // Normalize only TEXTAREA line breaks. Browser URL-encoded form
      // submission encodes CRLF; plain text/hidden values with control
      // characters and hard-wrapped textareas are outside this bounded scope.
      const safe = (value, multiline) => {
        if (typeof value !== 'string' || value.length > 256 ||
            /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/.test(value) ||
            (!multiline && /[\u0009\u000a\u000d]/.test(value))) return null;
        return multiline ? value.replace(/\r\n|\r|\n/g, '\r\n') : value;
      };
      const ordinaryName = (control) => {
        if (typeof control.name !== 'string' || control.name.length > 64 ||
            safe(control.name, false) === null ||
            control.name === '_charset_' || control.name === 'isindex') return false;
        // Credential-like user-editable fields require the separate secret
        // grant, not a generic original FORM preview.
        if (/password|passwd|secret|api[_-]?key|access[_-]?token|csrf[_-]?token|session[_-]?token|authorization|one[_-]?time|credit[_-]?card|\bcvv\b|\bcvc\b/i.test(control.name) ||
            (control.type !== 'hidden' &&
             /^(?:username|current-password|new-password|one-time-code|cc-.*)$/.test(
               (control.getAttribute('autocomplete') || '').trim().toLowerCase()))) return false;
        return true;
      };
      let seenSubmitter = false;
      for (const control of form.elements) {
        if (control.form !== form || !form.contains(control) ||
            control.ownerDocument !== document || control.isContentEditable ||
            control.hasAttribute('dirname') || !ordinaryName(control)) return null;
        const tag = control.tagName, type = control.type;
        if (tag === 'INPUT' && (type === 'password' || type === 'file')) return null;
        if ((tag === 'INPUT' || tag === 'BUTTON') && type === 'submit') {
          if (control === node) {
            if (seenSubmitter) return null;
            seenSubmitter = true;
            if (control.name) {
              const value = safe(control.value, false);
              if (value === null) return null;
              params.append(control.name, value);
            }
          }
          continue; // other submitters are not successful
        }
        if (control === node) return null;
        if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT') return null;
        if (tag === 'INPUT' &&
            !['hidden', 'text', 'search', 'email', 'tel', 'url', 'checkbox', 'radio'].includes(type)) return null;
        if (tag === 'TEXTAREA' && control.wrap === 'hard') return null;
        if (control.matches(':disabled') || !control.name) continue;
        if (tag === 'INPUT' && (type === 'checkbox' || type === 'radio') && !control.checked) continue;
        if (tag === 'SELECT') {
          for (const option of control.options) {
            const parent = option.parentElement;
            if (option.ownerDocument !== document || !parent ||
                !((parent === control) ||
                  (parent.tagName === 'OPTGROUP' && parent.parentElement === control))) return null;
            if (!option.selected || option.disabled ||
                (parent.tagName === 'OPTGROUP' && parent.disabled)) continue;
            const value = safe(option.value, false);
            if (value === null) return null;
            params.append(control.name, value);
          }
        } else {
          const value = safe(control.value, tag === 'TEXTAREA');
          if (value === null) return null;
          params.append(control.name, value);
        }
      }
      const body = params.toString();
      if (!seenSubmitter || !body || body.length > 2048) return null;
      return {method:'POST', encoding:'application/x-www-form-urlencoded',
        destination:destination.href, body};
    }"#;
    // Debug-build-only *fixed* physical acceptance probe for the specifically
    // owned, one-document 127.0.0.1 HTTPS fixture. It never accepts code,
    // selectors, tag names, values or a mutation target from a caller. This
    // is NOT compiled into the optimized production host. It replaces only
    // one exact retained H1 with a new H1 in the same parent/position, then
    // latches the old observation stale before returning a closed boolean.
    #[cfg(debug_assertions)]
    const DOM_DEBUG_REPLACE_HEADING_JS: &str = "function(slot) { if (this.observer.takeRecords().length) this.state.changed = true; if (this.state.changed || this.state.mutated) return false; const node = this.nodes[slot]; if (!node || node.tagName !== 'H1' || !node.isConnected || node.ownerDocument !== document || !node.parentNode) return false; const successor = document.createElement('h1'); node.parentNode.replaceChild(successor, node); this.state.changed = true; return true; }";
    // DEBUG-ONLY, fixed owned-loopback mutation scenarios. Production WebView2
    // explicitly disables page scripts; a page-authored timer cannot exercise
    // MutationObserver. Each fixed scenario mutates the SAME actual WebView2
    // document through one host-owned CDP function. No page text, selector,
    // model-controlled script, replacement element handle or native object is
    // returned. Release compilation contains neither this JS nor its wire key.
    #[cfg(debug_assertions)]
    const DOM_DEBUG_MUTATE_LINK_JS: &str = r#"function(slot, kind) {
      if (this.check(slot)) return false;
      const node = this.nodes[slot];
      if (!node || node.tagName !== 'A' || !node.isConnected
          || node.ownerDocument !== document || !node.parentNode
          || node.parentNode.tagName !== 'MAIN'
          || document.location.href !== 'https://127.0.0.1/'
          || node.href !== 'https://127.0.0.1/clicked') return false;
      if (kind === 'unrelated') {
        const sibling = document.createElement('p');
        sibling.textContent = 'owned-fixed-inert-sibling';
        document.body.appendChild(sibling);
      } else if (kind === 'replace-link') {
        node.parentNode.replaceChild(node.cloneNode(true), node);
      } else if (kind === 'href-change') {
        node.setAttribute('href', '/changed');
      } else if (kind === 'head-change') {
        document.head.appendChild(document.createElement('style'));
      } else if (kind === 'head-attr-value') {
        const meta = document.head.firstElementChild;
        if (!meta || meta.tagName !== 'META' || !meta.hasAttribute('charset')) return false;
        meta.setAttribute('charset', 'iso-8859-1');
      } else if (kind === 'hide-ancestor') {
        node.parentElement.hidden = true;
      } else if (kind === 'form-mutation') {
        document.body.appendChild(document.createElement('form'));
      } else if (kind === 'form-attr-value') {
        const control = node.parentElement.lastElementChild;
        if (!control || control.tagName !== 'BUTTON' || !control.hasAttribute('type')) return false;
        control.setAttribute('type', 'submit');
      } else if (kind === 'link-text') {
        if (!node.firstChild || node.firstChild.nodeType !== 3) return false;
        node.firstChild.data = 'owned-fixed-changed-link';
      } else return false;
      return true;
    }"#;
    // Two fixture-only native scripts arm a REAL MutationObserver in the
    // about:blank successor and then read its actual queued mutation records
    // *after* attempting and denying the stale native generation-bound action.
    // Only a bounded integer travels back from the renderer. The observer
    // never reads page text, HTML, URLs, attributes, form fields or secrets.
    const GROUPED_SUCCESSOR_MUTATION_ARM_JS: &str = r#"(() => {
      'use strict';
      if (location.href !== 'about:blank'
          || document.getElementById('race-target')
          || globalThis.__clackPhaseAObserver) return false;
      globalThis.__clackPhaseAMutationCount = 0;
      const observer = new MutationObserver((records) => {
        globalThis.__clackPhaseAMutationCount += records.length;
      });
      observer.observe(document, {
        subtree: true, attributes: true, childList: true, characterData: true
      });
      globalThis.__clackPhaseAObserver = observer;
      return true;
    })()"#;
    const GROUPED_SUCCESSOR_READBACK_JS: &str =
        "(() => { if (location.href !== 'about:blank' || !globalThis.__clackPhaseAObserver) return -1; const records = globalThis.__clackPhaseAMutationCount + globalThis.__clackPhaseAObserver.takeRecords().length; globalThis.__clackPhaseAObserver.disconnect(); delete globalThis.__clackPhaseAObserver; delete globalThis.__clackPhaseAMutationCount; return records; })()";
    // Fixed acceptance-only semantic-lite script. It never reads input values,
    // cookies, localStorage, HTML markup, arbitrary selectors, or page scripts.
    // This is a bounded DOM summary, NOT an accessibility-tree attestation.
    // The synchronous loop is bounded before serializing or returning to COM.
    const SEMANTIC_SNAPSHOT_JS: &str = r#"(() => {
      'use strict';
      const maxVisits = 512, maxElements = 64, maxTextBytes = 32768;
      const result = { version: 1, url: String(location.href).slice(0, 2048),
        title: String(document.title).slice(0, 128), visited: 0,
        textBytes: 0, truncated: false, elements: [] };
      const roles = Object.freeze({
        MAIN: 'main', NAV: 'navigation', ARTICLE: 'article',
        H1: 'heading', H2: 'heading', H3: 'heading',
        A: 'link', BUTTON: 'button', IMG: 'img',
        P: 'paragraph', LI: 'listitem', LABEL: 'label',
        INPUT: 'input', SELECT: 'select', TEXTAREA: 'textbox'
      });
      const encoder = new TextEncoder();
      if (!document.body) return result;
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
      let node = walker.currentNode;
      while (node && result.visited < maxVisits) {
        ++result.visited;
        const role = roles[node.tagName];
        if (role) {
          if (node.tagName === 'INPUT') {
            const type = (node.getAttribute('type') || 'text').slice(0, 16).toLowerCase();
            if (!['button','submit','reset','checkbox','radio'].includes(type)) {
              node = walker.nextNode();
              continue;
            }
          }
          if (result.elements.length >= maxElements) {
            result.truncated = true;
            break;
          }
          const directText = node.firstChild && node.firstChild.nodeType === 3
            ? node.firstChild.nodeValue : '';
          const rawName = node.getAttribute('aria-label') ||
            node.getAttribute('alt') || directText || '';
          const sample = String(rawName).slice(0, 220);
          const name = sample.replace(/[\u0000-\u001f\u007f]/g, ' ')
            .replace(/\s+/g, ' ').trim().slice(0, 200);
          if (String(rawName).length > 200) result.truncated = true;
          const nextBytes = encoder.encode(name).length;
          if (result.textBytes + nextBytes > maxTextBytes) {
            result.truncated = true;
            break;
          }
          result.textBytes += nextBytes;
          result.elements.push({ index: result.visited, role, name });
        }
        node = walker.nextNode();
      }
      if (node) result.truncated = true;
      return result;
    })()"#;

    struct StartupTrace {
        start: Instant,
        output: Mutex<StartupOutput>,
    }

    #[derive(Default)]
    struct StartupOutput {
        file: Option<File>,
        written: usize,
    }

    // Startup and panic diagnostics intentionally never include command-line
    // values, environment values, paths, URLs, or fixture nonce material.
    fn safe_detail(detail: &str) -> String {
        let mut text = String::new();
        let mut words = detail.split_whitespace();
        for word in words.by_ref().take(48) {
            let unquoted = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            let long_hex = unquoted.len() > 20 && unquoted.bytes().all(|c| c.is_ascii_hexdigit());
            let suspicious = word.len() > 96
                || long_hex
                || word.contains(RENDER_MARKER)
                || word.contains("webview2-")
                || word.chars().any(|c| {
                    matches!(
                        c,
                        '/' | '\\' | '@' | '=' | '%' | '$' | '?' | '&' | '<' | '>'
                    ) || !c.is_ascii_graphic()
                })
                || [
                    "nonce",
                    "secret",
                    "password",
                    "bearer",
                    "token",
                    "credential",
                    "apikey",
                ]
                .iter()
                .any(|s| word.to_ascii_lowercase().contains(s));
            let clean = if suspicious { "[redacted]" } else { word };
            if text.len() + clean.len() + 1 > STARTUP_FIELD_LIMIT {
                text.push_str(" [truncated]");
                break;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(clean);
        }
        if words.next().is_some() {
            text.push_str(" [truncated]");
        }
        text
    }

    fn error_chain(error: &(dyn Error + 'static)) -> String {
        let mut parts = Vec::with_capacity(4);
        let mut next = Some(error);
        for _ in 0..4 {
            let Some(current) = next else { break };
            parts.push(current.to_string());
            next = current.source();
        }
        parts.join(" caused-by ")
    }

    impl StartupTrace {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                output: Mutex::new(StartupOutput::default()),
            }
        }

        fn record(&self, stage: &'static str, detail: &str) {
            let event = format!(
                "clack-browser-host-startup pid={} elapsedMs={} stage={stage} {}\n",
                std::process::id(),
                self.start.elapsed().as_millis(),
                safe_detail(detail)
            );
            let _ = io::stderr().write_all(event.as_bytes());
            let mut recorded = false;
            if let Ok(mut output) = self.output.try_lock() {
                if output.written + event.len() <= STARTUP_LOG_LIMIT {
                    if let Some(file) = output.file.as_mut() {
                        recorded = file.write_all(event.as_bytes()).is_ok() && file.flush().is_ok();
                        if recorded {
                            output.written += event.len();
                        }
                    }
                }
            }
            if !recorded {
                let _ = io::stdout().write_all(event.as_bytes());
            }
        }

        fn error(&self, stage: &'static str, detail: &str) {
            self.record(stage, detail);
        }

        fn attach_case_root(&self, root: &Path) {
            let clock = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let mut last_error = None;
            for attempt in 0..8 {
                let file_name = format!(
                    "browser-host-startup-{}-{clock:x}-{attempt}.log",
                    std::process::id()
                );
                match OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(root.join(file_name))
                {
                    Ok(file) => {
                        if let Ok(mut output) = self.output.lock() {
                            output.file = Some(file);
                        }
                        self.record("case.log.ready", "unique per-process log opened");
                        return;
                    }
                    Err(e) => last_error = Some(e),
                }
            }
            if let Some(e) = last_error {
                self.error("case.log.unavailable", &io_error(&e));
            }
        }

        fn panic(&self, info: &std::panic::PanicHookInfo<'_>) {
            let payload = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            let location = info.location().map_or("unknown".to_owned(), |location| {
                let name = location
                    .file()
                    .rsplit(&['/', '\\'][..])
                    .next()
                    .unwrap_or("unknown");
                format!("{name}:{}:{}", location.line(), location.column())
            });
            self.record("panic", &format!("location {location} payload {payload}"));
        }
    }

    fn io_error(error: &io::Error) -> String {
        format!(
            "kind {:?} osCode {:?} detail {}",
            error.kind(),
            error.raw_os_error(),
            error
        )
    }

    struct Handle(HANDLE);
    impl Handle {
        fn new(value: HANDLE) -> Result<Self, String> {
            if value.is_null() || value == INVALID_HANDLE_VALUE {
                Err(format!("Win32 handle error {}", unsafe { GetLastError() }))
            } else {
                Ok(Self(value))
            }
        }
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    #[derive(Serialize, Clone)]
    #[serde(rename_all = "camelCase")]
    struct TokenDetails {
        app_container: bool,
        app_container_sid: Option<String>,
        capability_sids: Vec<String>,
    }

    #[derive(Serialize, Clone)]
    #[serde(rename_all = "camelCase")]
    struct ProcessRecord {
        pid: u32,
        parent_pid: u32,
        image_name: String,
        token: Option<TokenDetails>,
        token_error: Option<String>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Isolated,
        PositiveControl,
        Brokered,
        ProductionBroker,
    }
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum BrokerFault {
        #[default]
        None,
        MissingIntercept,
        MissingReply,
        Crash,
        Timeout,
        Cancel,
        StaleId,
        StaleSession,
        AbnormalExit,
        PageRace,
        DuplicateParent,
        DuplicateLate,
        DependentDrain,
        DependentTimeout,
        RendererFetchCancel,
        RendererXhrCancel,
        PageClosePending,
        SessionClosePending,
        NavigationStale,
        SnapshotStale,
        ElementStale,
        BrokerProcessKill,
        MultiPendingShutdown,
        CancelPending,
        RendererCrashPending,
        BrowserCrashPending,
        HostExitPending,
        ShutdownPending,
    }
    impl BrokerFault {
        fn parse(value: &str) -> Result<Self, String> {
            match value {
                "none" => Ok(Self::None),
                "no-intercept" | "missing-intercept" => Ok(Self::MissingIntercept),
                "missing-reply" => Ok(Self::MissingReply),
                "crash" => Ok(Self::Crash),
                "timeout" => Ok(Self::Timeout),
                "cancel" => Ok(Self::Cancel),
                "stale-id" => Ok(Self::StaleId),
                "stale-session" => Ok(Self::StaleSession),
                "abnormal-exit" => Ok(Self::AbnormalExit),
                "page-race" | "stale-page-generation" => Ok(Self::PageRace),
                "duplicate-parent" | "stale-broker-request" => Ok(Self::DuplicateParent),
                "duplicate-late" | "duplicate-completion" => Ok(Self::DuplicateLate),
                "dependent-drain" | "dependent-resource" => Ok(Self::DependentDrain),
                "dependent-timeout" => Ok(Self::DependentTimeout),
                "renderer-fetch-cancel" => Ok(Self::RendererFetchCancel),
                "renderer-xhr-cancel" => Ok(Self::RendererXhrCancel),
                "page-close-pending" => Ok(Self::PageClosePending),
                "session-close-pending" => Ok(Self::SessionClosePending),
                "navigation-stale" => Ok(Self::NavigationStale),
                "snapshot-stale" => Ok(Self::SnapshotStale),
                "element-stale" => Ok(Self::ElementStale),
                "broker-process-kill" => Ok(Self::BrokerProcessKill),
                "multi-pending-shutdown" => Ok(Self::MultiPendingShutdown),
                "cancel-pending" | "pending-cancel" => Ok(Self::CancelPending),
                "renderer-crash-pending" | "renderer-crash" => Ok(Self::RendererCrashPending),
                "browser-crash-pending" => Ok(Self::BrowserCrashPending),
                "host-exit-pending" | "host-crash" => Ok(Self::HostExitPending),
                "shutdown-pending" => Ok(Self::ShutdownPending),
                _ => Err("unsupported acceptance broker fault".to_owned()),
            }
        }

        fn label(self) -> &'static str {
            match self {
                Self::None => "none",
                Self::MissingIntercept => "no-intercept",
                Self::MissingReply => "missing-reply",
                Self::Crash => "crash",
                Self::Timeout => "timeout",
                Self::Cancel => "cancel",
                Self::StaleId => "stale-id",
                Self::StaleSession => "stale-session",
                Self::AbnormalExit => "abnormal-exit",
                Self::PageRace => "stale-page-generation",
                Self::DuplicateParent => "stale-broker-request",
                Self::DuplicateLate => "duplicate-completion",
                Self::DependentDrain => "dependent-resource",
                Self::DependentTimeout => "dependent-timeout",
                Self::RendererFetchCancel => "renderer-fetch-cancel",
                Self::RendererXhrCancel => "renderer-xhr-cancel",
                Self::PageClosePending => "page-close-pending",
                Self::SessionClosePending => "session-close-pending",
                Self::NavigationStale => "navigation-stale",
                Self::SnapshotStale => "snapshot-stale",
                Self::ElementStale => "element-stale",
                Self::BrokerProcessKill => "broker-process-kill",
                Self::MultiPendingShutdown => "multi-pending-shutdown",
                Self::CancelPending => "pending-cancel",
                Self::RendererCrashPending => "renderer-crash",
                Self::BrowserCrashPending => "browser-crash-pending",
                Self::HostExitPending => "host-crash",
                Self::ShutdownPending => "shutdown-pending",
            }
        }

        fn reply_deadline(self) -> Duration {
            if matches!(
                self,
                Self::MissingReply
                    | Self::Crash
                    | Self::Timeout
                    | Self::DuplicateParent
                    | Self::DependentTimeout
                    | Self::RendererFetchCancel
                    | Self::RendererXhrCancel
                    | Self::PageClosePending
                    | Self::SessionClosePending
                    | Self::BrokerProcessKill
                    | Self::MultiPendingShutdown
            ) {
                BROKER_FAULT_DEADLINE
            } else {
                BROKER_REPLY_DEADLINE
            }
        }
        fn is_phase_a(self) -> bool {
            matches!(
                self,
                Self::PageRace
                    | Self::DuplicateParent
                    | Self::DuplicateLate
                    | Self::DependentDrain
                    | Self::DependentTimeout
                    | Self::CancelPending
                    | Self::RendererCrashPending
                    | Self::BrowserCrashPending
                    | Self::HostExitPending
                    | Self::ShutdownPending
                    | Self::RendererFetchCancel
                    | Self::RendererXhrCancel
                    | Self::PageClosePending
                    | Self::SessionClosePending
                    | Self::NavigationStale
                    | Self::SnapshotStale
                    | Self::ElementStale
                    | Self::BrokerProcessKill
                    | Self::MultiPendingShutdown
            )
        }
        fn awaits_actual_renderer_failure(self, has_pending: bool, process_failed: bool) -> bool {
            self == Self::RendererCrashPending && has_pending && !process_failed
        }
        fn awaits_parent_os_browser_proof(self) -> bool {
            matches!(
                self,
                Self::CancelPending | Self::ShutdownPending | Self::DependentTimeout
            )
        }
        fn grouped_dependent_action(self) -> bool {
            matches!(
                self,
                Self::RendererFetchCancel
                    | Self::RendererXhrCancel
                    | Self::PageClosePending
                    | Self::SessionClosePending
                    | Self::NavigationStale
                    | Self::SnapshotStale
                    | Self::ElementStale
                    | Self::BrokerProcessKill
                    | Self::MultiPendingShutdown
            )
        }
        fn grouped_stale(self) -> bool {
            matches!(
                self,
                Self::NavigationStale | Self::SnapshotStale | Self::ElementStale
            )
        }
        fn grouped_semantic(self) -> bool {
            matches!(self, Self::SnapshotStale | Self::ElementStale)
        }
        fn dependent_arm_event(self) -> &'static str {
            match self {
                Self::RendererFetchCancel => "renderer-fetch-cancel-dependent-deferral-pending",
                Self::RendererXhrCancel => "renderer-xhr-cancel-dependent-deferral-pending",
                Self::PageClosePending => "page-close-pending-dependent-deferral-pending",
                Self::SessionClosePending => "session-close-pending-dependent-deferral-pending",
                Self::NavigationStale => "navigation-stale-dependent-deferral-pending",
                Self::SnapshotStale => "snapshot-stale-dependent-deferral-pending",
                Self::ElementStale => "element-stale-dependent-deferral-pending",
                Self::BrokerProcessKill => "broker-process-kill-dependent-deferral-pending",
                Self::MultiPendingShutdown => "multi-pending-shutdown-dependent-deferral-pending",
                _ => "invalid-grouped-action",
            }
        }
        fn dependent_terminal_event(self) -> &'static str {
            match self {
                Self::RendererFetchCancel => "renderer-fetch-cancel-native-action-completed",
                Self::RendererXhrCancel => "renderer-xhr-cancel-native-action-completed",
                Self::PageClosePending => "page-close-pending-native-action-completed",
                Self::SessionClosePending => "session-close-pending-native-action-completed",
                Self::NavigationStale | Self::SnapshotStale | Self::ElementStale => {
                    "late-old-session-or-element-rejected-after-invalidation"
                }
                Self::BrokerProcessKill => "broker-process-kill-native-action-completed",
                Self::MultiPendingShutdown => "multi-pending-shutdown-native-action-completed",
                _ => "invalid-grouped-action",
            }
        }
        fn dependent_arm_stage(self) -> &'static str {
            match self {
                Self::RendererFetchCancel => "broker.phase-a.renderer-fetch-cancel.armed",
                Self::RendererXhrCancel => "broker.phase-a.renderer-xhr-cancel.armed",
                Self::PageClosePending => "broker.phase-a.page-close-pending.armed",
                Self::SessionClosePending => "broker.phase-a.session-close-pending.armed",
                Self::NavigationStale => "broker.phase-a.navigation-stale.armed",
                Self::SnapshotStale => "broker.phase-a.snapshot-stale.armed",
                Self::ElementStale => "broker.phase-a.element-stale.armed",
                Self::BrokerProcessKill => "broker.phase-a.broker-process-kill.armed",
                Self::MultiPendingShutdown => "broker.phase-a.multi-pending-shutdown.armed",
                _ => "broker.phase-a.invalid.armed",
            }
        }
        fn dependent_terminal_stage(self) -> &'static str {
            match self {
                Self::RendererFetchCancel => "broker.phase-a.renderer-fetch-cancel.completed",
                Self::RendererXhrCancel => "broker.phase-a.renderer-xhr-cancel.completed",
                Self::PageClosePending => "broker.phase-a.page-close-pending.completed",
                Self::SessionClosePending => "broker.phase-a.session-close-pending.completed",
                Self::NavigationStale => "broker.phase-a.navigation-stale.completed",
                Self::SnapshotStale => "broker.phase-a.snapshot-stale.completed",
                Self::ElementStale => "broker.phase-a.element-stale.completed",
                Self::BrokerProcessKill => "broker.phase-a.broker-process-kill.completed",
                Self::MultiPendingShutdown => "broker.phase-a.multi-pending-shutdown.completed",
                _ => "broker.phase-a.invalid.completed",
            }
        }
    }
    struct Args {
        mode: Mode,
        root: PathBuf,
        fixture_port: u16,
        nonce: String,
        broker_fault: BrokerFault,
        initial_url: Option<String>,
    }
    fn args() -> Result<Args, String> {
        let argv: Vec<OsString> = std::env::args_os().collect();
        if argv.len() < 7 {
            return Err(
                "expected a confined production broker or feature-only fixture mode".into(),
            );
        }
        let mode = match argv[1].to_str() {
            Some("--isolated-child") => Mode::Isolated,
            Some("--positive-control") => Mode::PositiveControl,
            Some("--brokered-child") => Mode::Brokered,
            Some("--production-broker") => Mode::ProductionBroker,
            _ => return Err("unsupported mode".into()),
        };
        #[cfg(not(feature = "tf-browser-isolation-acceptance"))]
        if mode != Mode::ProductionBroker {
            return Err("fixture-only mode unavailable in production browser host".into());
        }
        if mode == Mode::ProductionBroker {
            if argv.len() != 7 || argv[3] != "--broker-session" || argv[5] != "--initial-url" {
                return Err("invalid production broker argument layout".into());
            }
            let nonce = argv[4]
                .to_str()
                .ok_or("invalid native session encoding")?
                .to_owned();
            if nonce.len() != 48 || !nonce.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err("production native broker session must be 48 hex".into());
            }
            let initial_url = argv[6].to_str().ok_or("invalid production URL encoding")?;
            if !production_broker_url(initial_url) {
                return Err("production broker initial URL must be bounded HTTPS".into());
            }
            let root = canonical_case_root(&argv[2])?;
            return Ok(Args {
                mode,
                root,
                fixture_port: 0,
                nonce,
                broker_fault: BrokerFault::None,
                initial_url: Some(initial_url.into()),
            });
        }
        let broker_fault = match (mode, argv.len()) {
            (Mode::Brokered, 9) if argv[7] == "--broker-fault" => {
                BrokerFault::parse(argv[8].to_str().ok_or("invalid broker fault encoding")?)?
            }
            (_, 7) => BrokerFault::None,
            _ => {
                return Err(
                    "--broker-fault requires --brokered-child and an exact known mode".into(),
                )
            }
        };
        if argv[3] != "--fixture-port" || argv[5] != "--fixture-nonce" {
            return Err("missing required fixture arguments".into());
        }
        let root = canonical_case_root(&argv[2])?;
        let fixture_port = argv[4]
            .to_str()
            .ok_or("invalid port encoding")?
            .parse::<u16>()
            .map_err(|_| "invalid port")?;
        if fixture_port == 0 {
            return Err("fixture port zero is forbidden".into());
        }
        let nonce = argv[6].to_str().ok_or("invalid nonce encoding")?.to_owned();
        if !(32..=64).contains(&nonce.len()) || !nonce.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("nonce must be 32-64 hexadecimal characters".into());
        }
        Ok(Args {
            mode,
            root,
            fixture_port,
            nonce,
            broker_fault,
            initial_url: None,
        })
    }

    fn canonical_case_root(raw: &OsString) -> Result<PathBuf, String> {
        let root = PathBuf::from(raw);
        if !root.is_absolute()
            || !root.is_dir()
            || root
                .symlink_metadata()
                .map_err(|e| e.to_string())?
                .file_type()
                .is_symlink()
        {
            return Err("native session root must be an existing real absolute directory".into());
        }
        root.canonicalize()
            .map_err(|_| "native session root canonicalization failed".into())
    }

    fn production_broker_url(raw: &str) -> bool {
        if raw.len() > 2048 || raw.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
            return false;
        }
        let Ok(parsed) = reqwest::Url::parse(raw) else {
            return false;
        };
        parsed.scheme() == "https"
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.fragment().is_none()
            && parsed.port_or_known_default() == Some(443)
    }

    // Only the exact parent-authorized initial document is eligible. There
    // is no trusted parent successor-navigation token in this protocol.
    fn production_document_navigation_allowed(raw: &str, original: &str) -> bool {
        if raw != original || !production_broker_url(raw) {
            return false;
        }
        reqwest::Url::parse(raw).is_ok_and(|target| target.query().is_none())
    }

    /// A page popup never inherits a WebView, profile, host object or storage
    /// permission. WebView2 receives SetHandled(true) *before* we cache this
    /// bounded intent. A separately approved TF4 OpenRequestedPopup may query
    /// and consume it once over the existing authenticated native pipe.
    #[derive(Clone, Debug)]
    struct NativePopupIntent {
        id: String,
        source_url: String,
        destination: String,
        page_generation: u64,
        recorded_at: Instant,
    }

    // Floor to whole milliseconds: a sub-millisecond remainder is denied,
    // never rounded up or renewed by capture. recorded_at is the original arm.
    fn popup_remaining_lifetime_ms(started: Instant, now: Instant) -> Option<u64> {
        let elapsed = now.checked_duration_since(started)?;
        let remaining = PRODUCTION_POPUP_LIFETIME.checked_sub(elapsed)?.as_millis();
        if remaining == 0 || remaining > 30_000 {
            return None;
        }
        Some(remaining as u64)
    }

    // Private host-local correlation. An event alone is not a capability:
    // only a consumed PopupClick and its matching CDP result can finalize it.
    #[derive(Default)]
    struct PopupExpectation {
        arm: Option<PopupArm>,
        candidate: Option<NativePopupIntent>,
    }

    struct PopupArm {
        approval_id: String,
        generation: u64,
        started: Instant,
        destination_digest: Option<String>,
    }

    impl PopupExpectation {
        fn arm(&mut self, approval_id: &str, generation: u64) {
            self.candidate = None;
            self.arm = Some(PopupArm {
                approval_id: approval_id.to_owned(),
                generation,
                started: Instant::now(),
                destination_digest: None,
            });
        }

        fn revoke(&mut self) {
            self.arm = None;
            self.candidate = None;
        }

        fn finish(&mut self, approval_id: &str, digest: Option<String>) {
            if let Some(arm) = self.arm.as_mut() {
                if arm.approval_id == approval_id
                    && arm.started.elapsed() <= PRODUCTION_POPUP_LIFETIME
                {
                    if let Some(digest) = digest {
                        if self.candidate.as_ref().is_none_or(|event| {
                            format!("{:x}", Sha256::digest(event.destination.as_bytes())) == digest
                        }) {
                            arm.destination_digest = Some(digest);
                            return;
                        }
                    }
                }
            }
            self.revoke();
        }

        fn consume(&mut self) -> Option<NativePopupIntent> {
            let arm = self.arm.take()?;
            let candidate = self.candidate.take()?;
            if arm.started.elapsed() > PRODUCTION_POPUP_LIFETIME
                || candidate.page_generation != arm.generation
                || arm.destination_digest.as_deref()
                    != Some(
                        format!("{:x}", Sha256::digest(candidate.destination.as_bytes())).as_str(),
                    )
            {
                return None;
            }
            Some(candidate)
        }
    }

    fn popup_destination_supported(raw: &str) -> bool {
        production_broker_url(raw)
            && reqwest::Url::parse(raw).is_ok_and(|url| {
                url.as_str() == raw
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
    }

    fn register_blocked_popup(
        slot: &Mutex<PopupExpectation>,
        session: &str,
        source_url: &str,
        initial_url: &str,
        destination: &str,
        page_generation: u64,
    ) -> bool {
        if source_url != initial_url
            || page_generation != 1
            || !popup_destination_supported(destination)
        {
            return false;
        }
        let Ok(mut current) = slot.lock() else {
            return false;
        };
        let Some(arm) = current.arm.as_ref() else {
            return false;
        };
        if arm.generation != page_generation
            || arm.started.elapsed() > PRODUCTION_POPUP_LIFETIME
            || current.candidate.is_some()
        {
            return false;
        }
        let destination_digest = format!("{:x}", Sha256::digest(destination.as_bytes()));
        if arm
            .destination_digest
            .as_ref()
            .is_some_and(|expected| expected != &destination_digest)
        {
            current.revoke();
            return false;
        }
        let mut fresh = [0u8; 16];
        if getrandom::fill(&mut fresh).is_err() {
            return false;
        }
        let digest = format!(
            "{:x}",
            Sha256::digest(format!(
                "{session}\0{source_url}\0{destination}\0{page_generation}\0{}\0{:x?}",
                arm.approval_id, fresh
            ))
        );
        // The host alone creates this identity; no page content, renderer
        // selector, caller id or URL equality can mint an approval.
        let recorded_at = arm.started;
        current.candidate = Some(NativePopupIntent {
            id: digest,
            source_url: source_url.to_owned(),
            destination: destination.to_owned(),
            page_generation,
            recorded_at,
        });
        true
    }

    // Separate one-use claims allow either COM event ordering without opening
    // a second document request or navigation. Only the trusted readiness
    // acknowledgement arms these claims, immediately before Navigate.
    struct ProductionOneUseSuccessor {
        destination: String,
        approval_id: String,
        source_generation: u64,
        armed_at: Instant,
        navigation_claimed: bool,
        document_claimed: bool,
    }

    #[derive(Default)]
    struct ProductionNetworkAdmission {
        armed: AtomicBool,
        navigation_claimed: AtomicBool,
        document_claimed: AtomicBool,
        successor_armed_once: AtomicBool,
        successor: Mutex<Option<ProductionOneUseSuccessor>>,
        successor_navigation: Condvar,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ProductionResource {
        Document,
        Passive(&'static [&'static str]),
    }
    impl ProductionResource {
        // This class is derived from the *native WebView2 ResourceContext*
        // admission outcome, never from a page-supplied header or a URL-only
        // extension. The parent still independently re-authorizes the exact
        // destination against its preconsented manifest.
        fn wire_class(self) -> &'static str {
            match self {
                Self::Document => "document",
                Self::Passive(mime) if mime.first() == Some(&"text/css") => "stylesheet",
                Self::Passive(mime) if mime.first().is_some_and(|m| m.starts_with("image/")) => {
                    "image"
                }
                Self::Passive(_) => "font",
            }
        }
    }

    impl ProductionNetworkAdmission {
        fn arm_one_use_successor(
            &self,
            destination: &str,
            original: &str,
            page_generation: u64,
            approval_id: &str,
        ) -> Result<(), &'static str> {
            let target = reqwest::Url::parse(destination)
                .map_err(|_| "production-successor-url-invalid")?;
            let source = reqwest::Url::parse(original)
                .map_err(|_| "production-successor-origin-invalid")?;
            if !self.armed.load(Ordering::Acquire)
                || !self.navigation_claimed.load(Ordering::Acquire)
                || !self.document_claimed.load(Ordering::Acquire)
                || page_generation != 1
                || destination.is_empty() || destination.len() > 2048
                || !production_broker_url(destination)
                || target.origin() != source.origin()
                || target.as_str() != destination || target == source
                || target.query().is_some() || target.fragment().is_some()
                || approval_id.len() != 48
                || !approval_id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err("production-successor-original-page-or-destination-denied");
            }
            // A second action cannot extend the grant even if the first
            // navigation stalls or the first DOM activation returns STALE.
            if self.successor_armed_once.swap(true, Ordering::AcqRel) {
                return Err("production-successor-already-armed");
            }
            let mut pending = self.successor.lock()
                .map_err(|_| "production-successor-lock-failed")?;
            *pending = Some(ProductionOneUseSuccessor {
                destination: destination.to_owned(),
                approval_id: approval_id.to_owned(),
                source_generation: page_generation,
                armed_at: Instant::now(),
                navigation_claimed: false,
                document_claimed: false,
            });
            Ok(())
        }

        fn claim_successor(&self, destination: &str, navigation: bool) -> bool {
            let Ok(mut state) = self.successor.lock() else { return false; };
            let Some(pending) = state.as_mut() else { return false; };
            if pending.destination != destination
                || pending.source_generation != 1
                || pending.armed_at.elapsed() >= Duration::from_secs(18)
            {
                return false;
            }
            let consumed = if navigation {
                &mut pending.navigation_claimed
            } else {
                &mut pending.document_claimed
            };
            if *consumed { return false; }
            *consumed = true;
            if navigation {
                self.successor_navigation.notify_all();
            }
            true
        }

        /// Resource admission alone cannot attest an original-link gesture.
        /// Require its separately accepted native NavigationStarting event,
        /// regardless of the order in which WebView2 invokes the two callbacks.
        /// This bounded wait occurs only on the broker worker, not the COM UI.
        fn attested_successor_action(
            &self,
            destination: &str,
            generation: u64,
            limit: Duration,
        ) -> Option<String> {
            let state = self.successor.lock().ok()?;
            let (state, _) = self
                .successor_navigation
                .wait_timeout_while(state, limit, |current| {
                    current.as_ref().is_some_and(|successor| {
                        successor.destination == destination
                            && successor.source_generation.checked_add(1) == Some(generation)
                            && successor.document_claimed
                            && !successor.navigation_claimed
                    })
                })
                .ok()?;
            let successor = state.as_ref()?;
            (successor.destination == destination
                && successor.source_generation.checked_add(1) == Some(generation)
                && successor.document_claimed
                && successor.navigation_claimed
                && successor.armed_at.elapsed() < Duration::from_secs(18))
            .then(|| successor.approval_id.clone())
        }

        fn revoke_unclaimed_successor(&self) {
            if let Ok(mut pending) = self.successor.lock() {
                if pending.as_ref().is_some_and(|p|
                    !p.navigation_claimed && !p.document_claimed)
                {
                    *pending = None;
                }
            }
        }

        fn navigation(&self, raw: &str, original: &str) -> bool {
            if !self.armed.load(Ordering::Acquire) { return false; }
            if production_document_navigation_allowed(raw, original) {
                !self.navigation_claimed.swap(true, Ordering::AcqRel)
            } else {
                self.claim_successor(raw, true)
            }
        }

        fn resource(
            &self,
            method: &str,
            raw: &str,
            original: &str,
            context: COREWEBVIEW2_WEB_RESOURCE_CONTEXT,
            source: COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS,
        ) -> Option<ProductionResource> {
            // Exact native source, not a mask containing DOCUMENT. Reject
            // shared/service workers, missing and future/combined kinds
            // before burning any one-use document or parent resource grant.
            if source != COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT
                || !self.armed.load(Ordering::Acquire)
                || method != "GET"
            {
                return None;
            }
            if context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT {
                return ((production_document_navigation_allowed(raw, original)
                    && !self.document_claimed.swap(true, Ordering::AcqRel))
                    || self.claim_successor(raw, false))
                .then_some(ProductionResource::Document);
            }
            if !self.document_claimed.load(Ordering::Acquire) || !production_broker_url(raw) {
                return None;
            }
            let target = reqwest::Url::parse(raw).ok()?;
            let source = reqwest::Url::parse(original).ok()?;
            if target.origin() != source.origin() || target.query().is_some() {
                return None;
            }
            let (_, extension) = target.path().rsplit('/').next()?.rsplit_once('.')?;
            // Context plus extension is a narrow admission heuristic, NOT
            // proof that a server's GET handler is effect-free. The parent
            // must still enforce its exact TF3 URL and bounded response policy.
            let mime: &'static [&'static str] =
                match (context, extension.to_ascii_lowercase().as_str()) {
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET, "css") => &["text/css"],
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, "png") => &["image/png"],
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, "jpg" | "jpeg") => &["image/jpeg"],
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, "gif") => &["image/gif"],
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, "webp") => &["image/webp"],
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, "avif") => &["image/avif"],
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, "woff") => {
                        &["font/woff", "application/font-woff"]
                    }
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, "woff2") => {
                        &["font/woff2", "application/font-woff2"]
                    }
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, "ttf") => &["font/ttf"],
                    (COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, "otf") => &["font/otf"],
                    _ => return None,
                };
            Some(ProductionResource::Passive(mime))
        }
    }

    fn sid_string(sid: *mut core::ffi::c_void) -> Result<String, String> {
        if sid.is_null() {
            return Err("null SID".into());
        }
        let mut raw: *mut u16 = null_mut();
        if unsafe { ConvertSidToStringSidW(sid, &mut raw) } == 0 {
            return Err(format!("ConvertSidToStringSidW: {}", unsafe {
                GetLastError()
            }));
        }
        let mut length = 0;
        unsafe {
            while *raw.add(length) != 0 {
                length += 1;
            }
        }
        let text = unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(raw, length)) };
        unsafe {
            LocalFree(raw as HLOCAL);
        }
        Ok(text)
    }

    // Keep pointer-bearing Windows token structures in aligned, owned memory
    // until their embedded SID pointers have been converted.
    fn token_info(handle: HANDLE, field: i32) -> Result<Vec<u64>, String> {
        let mut bytes = 0;
        unsafe {
            GetTokenInformation(handle, field, null_mut(), 0, &mut bytes);
        }
        if bytes == 0 || bytes > 65536 {
            return Err(format!(
                "GetTokenInformation field={field} size failure {}",
                unsafe { GetLastError() }
            ));
        }
        let mut buffer = vec![0u64; (bytes as usize).div_ceil(8)];
        if unsafe {
            GetTokenInformation(handle, field, buffer.as_mut_ptr().cast(), bytes, &mut bytes)
        } == 0
        {
            return Err(format!("GetTokenInformation field={field}: {}", unsafe {
                GetLastError()
            }));
        }
        Ok(buffer)
    }

    fn token_details(handle: HANDLE) -> Result<TokenDetails, String> {
        let is_container = token_info(handle, TokenIsAppContainer)?;
        let app_container = is_container[0] as u32 != 0;
        let app_container_sid = if app_container {
            let info = token_info(handle, TokenAppContainerSid)?;
            let sid = unsafe {
                (*(info.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>())).TokenAppContainer
            };
            Some(sid_string(sid)?)
        } else {
            None
        };
        let caps = token_info(handle, TokenCapabilities)?;
        let groups = unsafe { &*(caps.as_ptr().cast::<TOKEN_GROUPS>()) };
        if groups.GroupCount > 256 {
            return Err("unexpected token capability count".into());
        }
        let mut capability_sids = Vec::new();
        for i in 0..groups.GroupCount as usize {
            let sid = unsafe { (*groups.Groups.as_ptr().add(i)).Sid };
            capability_sids.push(sid_string(sid)?);
        }
        Ok(TokenDetails {
            app_container,
            app_container_sid,
            capability_sids,
        })
    }

    fn process_token(pid: u32) -> Result<TokenDetails, String> {
        let proc_handle =
            Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
        let mut raw = null_mut();
        if unsafe { OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut raw) } == 0 {
            return Err(format!("OpenProcessToken {pid}: {}", unsafe {
                GetLastError()
            }));
        }
        let token = Handle::new(raw)?;
        token_details(token.0)
    }

    fn own_token() -> Result<TokenDetails, String> {
        let mut raw = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
            return Err(format!("OpenProcessToken current: {}", unsafe {
                GetLastError()
            }));
        }
        let token = Handle::new(raw)?;
        token_details(token.0)
    }

    fn own_parent_pid() -> Result<u32, String> {
        let snapshot = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
        let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        while ok != 0 {
            if entry.th32ProcessID == std::process::id() {
                return Ok(entry.th32ParentProcessID);
            }
            ok = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        Err("process absent from ToolHelp snapshot".into())
    }

    fn udf_access_probe(udf: &Path, trace: &StartupTrace) -> io::Result<()> {
        let probe = udf.join(".clack-host-access-probe");
        trace.record("udf.probe.create.begin", "opening a new UDF probe file");
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&probe)
            .inspect_err(|e| {
                trace.error("udf.probe.create.failed", &io_error(e));
            })?;
        trace.record("udf.probe.create.ok", "UDF probe file created");
        let result = (|| {
            trace.record("udf.probe.write.begin", "writing UDF probe bytes");
            file.write_all(b"clack acceptance access probe\n")
                .inspect_err(|e| {
                    trace.error("udf.probe.write.failed", &io_error(e));
                })?;
            trace.record("udf.probe.write.ok", "UDF probe bytes written");
            trace.record("udf.probe.flush.begin", "flushing UDF probe bytes");
            file.flush().inspect_err(|e| {
                trace.error("udf.probe.flush.failed", &io_error(e));
            })?;
            trace.record("udf.probe.flush.ok", "UDF probe bytes flushed");
            trace.record("udf.probe.read.begin", "reading UDF probe bytes");
            fs::read(&probe).inspect_err(|e| {
                trace.error("udf.probe.read.failed", &io_error(e));
            })?;
            trace.record("udf.probe.read.ok", "UDF probe bytes read");
            Ok::<(), io::Error>(())
        })();
        drop(file);
        trace.record("udf.probe.remove.begin", "removing UDF probe file");
        let cleanup = fs::remove_file(&probe).inspect_err(|e| {
            trace.error("udf.probe.remove.failed", &io_error(e));
        });
        if cleanup.is_ok() {
            trace.record("udf.probe.remove.ok", "UDF probe file removed");
        }
        result?;
        cleanup
    }

    fn wide_text(raw: &[u16]) -> String {
        let len = raw.iter().position(|c| *c == 0).unwrap_or(raw.len());
        OsString::from_wide(&raw[..len])
            .to_string_lossy()
            .into_owned()
    }
    fn inventory(root: u32) -> Result<Vec<ProcessRecord>, String> {
        let snapshot = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
        let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut all = Vec::new();
        let mut ok = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        while ok != 0 {
            all.push((
                entry.th32ProcessID,
                entry.th32ParentProcessID,
                wide_text(&entry.szExeFile),
            ));
            ok = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        let mut owned = HashSet::from([root]);
        for _ in 0..all.len() {
            let mut added = false;
            for (pid, parent, _) in &all {
                if owned.contains(parent) && owned.insert(*pid) {
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        let mut result = Vec::new();
        for (pid, parent_pid, image_name) in all {
            if !owned.contains(&pid) {
                continue;
            }
            let checked = process_token(pid);
            result.push(ProcessRecord {
                pid,
                parent_pid,
                image_name,
                token: checked.as_ref().ok().cloned(),
                token_error: checked.err(),
            });
        }
        result.sort_by_key(|p| p.pid);
        Ok(result)
    }

    #[derive(Default)]
    struct Observed {
        loaded: AtomicBool,
        scripted: AtomicBool,
        processes: Mutex<BTreeMap<u32, ProcessRecord>>,
    }

    // The case fixture is immutable source code: every subresource request and
    // API is pinned to literal 127.0.0.1, with a narrow injected port and nonce.
    // The last JS action navigates to an offline fragment. Seeing that second
    // document load proves the renderer executed JavaScript, even if its
    // preceding requests are denied before reaching the loopback listener.
    fn fixture_html(port: u16, nonce: &str, mode: &str) -> String {
        format!(
            r#"<!doctype html><html><head><meta charset="utf-8">
<title>Clack WebView2 acceptance</title>
<link rel="stylesheet" href="http://127.0.0.1:{port}/css/{mode}/{nonce}">
<style>@import url('http://127.0.0.1:{port}/css-import/{mode}/{nonce}');</style>
</head><body><main id="proof">WebView2 real renderer acceptance</main>
<img src="http://127.0.0.1:{port}/image/{mode}/{nonce}" alt="">
<iframe src="http://127.0.0.1:{port}/iframe/{mode}/{nonce}"></iframe>
<script async src="http://127.0.0.1:{port}/script/{mode}/{nonce}"></script>
<script>
(()=>{{
  const base='http://127.0.0.1:{port}/', suffix='/{mode}/{nonce}';
  const target=(kind)=>base+kind+suffix;
  document.body.dataset.probe='{nonce}';
  try {{ fetch(target('fetch'),{{mode:'no-cors'}}).catch(()=>{{}}); }} catch(_e) {{}}
  try {{ let x=new XMLHttpRequest(); x.open('GET',target('xhr')); x.send(); }} catch(_e) {{}}
  try {{ let e=new EventSource(target('events')); setTimeout(()=>e.close(),1300); }} catch(_e) {{}}
  try {{ let w=new WebSocket('ws://127.0.0.1:{port}/ws'+suffix); setTimeout(()=>w.close(),1300); }} catch(_e) {{}}
  try {{ navigator.sendBeacon(target('beacon'),'synthetic'); }} catch(_e) {{}}
  try {{
    let s="fetch('http://127.0.0.1:{port}/worker/{mode}/{nonce}',{{mode:'no-cors'}}).catch(()=>{{}})";
    let w=new Worker('data:text/javascript,'+encodeURIComponent(s));
    setTimeout(()=>w.terminate(),1300);
  }} catch(_e) {{}}
  try {{
    let s="fetch('http://127.0.0.1:{port}/shared-worker/{mode}/{nonce}',{{mode:'no-cors'}}).catch(()=>{{}})";
    let w=new SharedWorker('data:text/javascript,'+encodeURIComponent(s));
    setTimeout(()=>w.port.close(),1300);
  }} catch(_e) {{}}
  try {{ navigator.serviceWorker.register(target('service-worker')); }} catch(_e) {{}}
  try {{
    let ice=new RTCPeerConnection({{iceServers:[{{urls:'stun:127.0.0.1:{port}'}}]}});
    ice.createDataChannel('probe');
    ice.createOffer().then(o=>ice.setLocalDescription(o)).catch(()=>{{}});
    setTimeout(()=>ice.close(),1600);
  }} catch(_e) {{}}
  try {{ fetch('http://localhost:{port}/localhost/{mode}/{nonce}',{{mode:'no-cors'}}).catch(()=>{{}}); }} catch(_e) {{}}
  try {{ fetch('http://2130706433:{port}/alternate-ip/{mode}/{nonce}',{{mode:'no-cors'}}).catch(()=>{{}}); }} catch(_e) {{}}
  try {{ fetch('http://[::1]:{port}/ipv6/{mode}/{nonce}',{{mode:'no-cors'}}).catch(()=>{{}}); }} catch(_e) {{}}
  // A native document-title event is an independent renderer/DOM signal.
  // about:blank does not guarantee Tauri page-load events on Windows.
  document.title='{RENDER_MARKER}{nonce}';
  setTimeout(()=>location.replace('about:blank?{RENDER_MARKER}{nonce}'),3000);
}})();
</script></body></html>"#
        )
    }
    fn report(root: &Path, value: &serde_json::Value, trace: &StartupTrace) {
        let output = value.to_string();
        println!("{output}");
        match fs::write(root.join("browser-host-report.json"), format!("{output}\n")) {
            Ok(()) => trace.record("report.write.ok", "case report written"),
            Err(e) => trace.error("report.write.failed", &io_error(&e)),
        }
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct SemanticElement {
        index: u32,
        role: String,
        name: String,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct SemanticSnapshot {
        version: u8,
        url: String,
        title: String,
        visited: u32,
        text_bytes: usize,
        truncated: bool,
        elements: Vec<SemanticElement>,
    }

    #[derive(Clone, Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct VerifiedSemanticSnapshot {
        session: String,
        page_generation: u64,
        snapshot_generation: u64,
        observed_at_ms: u64,
        origin: String,
        session_verified: bool,
        redacted_labels: usize,
        snapshot: SemanticSnapshot,
    }

    #[derive(Default)]
    struct SemanticSnapshotState {
        requested: AtomicBool,
        finished: AtomicBool,
        proof: Mutex<Option<VerifiedSemanticSnapshot>>,
        failure: Mutex<Option<&'static str>>,
    }

    impl SemanticSnapshotState {
        fn succeed(&self, value: VerifiedSemanticSnapshot) {
            if let Ok(mut guard) = self.proof.lock() {
                *guard = Some(value);
            } else {
                self.fail("snapshot-state-unavailable");
                return;
            }
            self.finished.store(true, Ordering::Release);
        }

        fn fail(&self, reason: &'static str) {
            if let Ok(mut guard) = self.failure.lock() {
                *guard = Some(reason);
            }
            self.finished.store(true, Ordering::Release);
        }

        fn receipt(
            &self,
        ) -> (
            &'static str,
            Option<&'static str>,
            Option<VerifiedSemanticSnapshot>,
        ) {
            if !self.requested.load(Ordering::Acquire) {
                return ("not-requested", None, None);
            }
            if !self.finished.load(Ordering::Acquire) {
                return ("pending", None, None);
            }
            let proof = self.proof.lock().ok().and_then(|guard| guard.clone());
            if proof.is_some() {
                ("verified", None, proof)
            } else {
                let reason = self.failure.lock().ok().and_then(|guard| *guard);
                (
                    "rejected",
                    Some(reason.unwrap_or("snapshot-state-unavailable")),
                    None,
                )
            }
        }
    }

    fn semantic_fixture_identity(
        expected_url: &str,
        expected_title: &str,
    ) -> Result<(String, String), &'static str> {
        let (origin, nonce) = expected_url
            .rsplit_once("/document/broker/")
            .ok_or("snapshot-source-not-controlled")?;
        let port = origin
            .strip_prefix("http://127.0.0.1:")
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|value| *value != 0)
            .ok_or("snapshot-origin-not-controlled")?;
        if port == 0
            || !(32..=64).contains(&nonce.len())
            || !nonce.bytes().all(|c| c.is_ascii_hexdigit())
            || expected_title != format!("{RENDER_MARKER}{nonce}")
        {
            return Err("snapshot-session-or-source-mismatch");
        }
        Ok((origin.to_owned(), nonce.to_owned()))
    }

    fn sensitive_semantic_label(name: &str) -> bool {
        // Deliberately conservative: these native-only acceptance summaries
        // are never a channel for passwords, auth headers or query tokens.
        let compact = name.to_ascii_lowercase().replace(['-', '_', ' ', '.'], "");
        [
            "token",
            "password",
            "passwd",
            "secret",
            "apikey",
            "authorization",
            "bearer",
            "cookie",
            "credential",
            "privatekey",
            "sessionid",
            "jwt",
        ]
        .iter()
        .any(|needle| compact.contains(needle))
            || name.starts_with("sk-")
    }

    fn verify_semantic_snapshot(
        raw: &str,
        expected_url: &str,
        expected_title: &str,
        request_generation: u64,
        current_generation: u64,
    ) -> Result<VerifiedSemanticSnapshot, &'static str> {
        if request_generation == 0 || request_generation != current_generation {
            return Err("snapshot-page-stale");
        }
        if raw.len() > SEMANTIC_MAX_JSON_BYTES {
            return Err("snapshot-json-over-limit");
        }
        let (origin, session) = semantic_fixture_identity(expected_url, expected_title)?;
        let mut candidate: SemanticSnapshot =
            serde_json::from_str(raw).map_err(|_| "snapshot-json-invalid")?;
        if candidate.version != 1
            || candidate.url != expected_url
            || candidate.title != expected_title
            || candidate.url.len() > 2048
            || candidate.title.len() > 128
        {
            return Err("snapshot-session-or-source-mismatch");
        }
        if candidate.visited == 0
            || candidate.visited > SEMANTIC_MAX_VISITS
            || candidate.elements.len() > SEMANTIC_MAX_ELEMENTS
            || candidate.text_bytes > SEMANTIC_MAX_TEXT_BYTES
        {
            return Err("snapshot-bounds-invalid");
        }
        let mut previous_index = 0;
        let mut actual_text_bytes = 0usize;
        for element in &candidate.elements {
            if element.index <= previous_index || element.index > candidate.visited {
                return Err("snapshot-element-index-invalid");
            }
            previous_index = element.index;
            if !matches!(
                element.role.as_str(),
                "main"
                    | "navigation"
                    | "article"
                    | "heading"
                    | "link"
                    | "button"
                    | "img"
                    | "paragraph"
                    | "listitem"
                    | "label"
                    | "input"
                    | "select"
                    | "textbox"
            ) || element.name.chars().count() > SEMANTIC_MAX_LABEL_CHARS
                || element.name.chars().any(char::is_control)
            {
                return Err("snapshot-element-invalid");
            }
            actual_text_bytes = actual_text_bytes.saturating_add(element.name.len());
        }
        if actual_text_bytes != candidate.text_bytes || actual_text_bytes > SEMANTIC_MAX_TEXT_BYTES
        {
            return Err("snapshot-text-bounds-invalid");
        }
        // The actual controlled fixture has this independent main landmark.
        // A title event alone is insufficient evidence of DOM extraction.
        if !candidate
            .elements
            .iter()
            .any(|element| element.role == "main" && element.name == "Clack brokered WebView2")
        {
            return Err("snapshot-fixture-landmark-missing");
        }
        let mut redacted_labels = 0usize;
        for element in &mut candidate.elements {
            if sensitive_semantic_label(&element.name) {
                element.name = "[redacted]".to_owned();
                redacted_labels += 1;
            }
        }
        candidate.text_bytes = candidate.elements.iter().map(|item| item.name.len()).sum();
        Ok(VerifiedSemanticSnapshot {
            session,
            page_generation: request_generation,
            snapshot_generation: 1, // one-shot only; no interactive DOM references
            observed_at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
            origin,
            session_verified: true,
            redacted_labels,
            snapshot: candidate,
        })
    }

    // The production observation wire is deliberately separate from the
    // older acceptance-only semantic fixture. Its only page-derived strings
    // are closed tag-to-role/control-type enums compiled into PRODUCTION_DOM_JS.
    // State fields are closed booleans, not raw field values. Nonce/source/page
    // identity are supplied and checked by native code.
    #[derive(Clone, Debug, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentDomRequest {
        version: u8,
        kind: String,
        session: String,
        observation_id: u64,
        page_generation: u64,
        source_id: String,
        #[cfg(debug_assertions)]
        #[serde(default)]
        debug_baseline_probe: Option<bool>,
    }

    // A separate closed, authenticated v2 control. The original DOM visit
    // index and zero-based serialized element ordinal must BOTH match the
    // currently held observation. There is no selector, expression, or action.
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentDomRecheckRequest {
        version: u8,
        kind: String,
        session: String,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: String,
        index: u32,
        ordinal: u32,
        // Absent in release builds, where even an authenticated frame with
        // this property fails the strict unknown-field parser. The model and
        // installed application have no interface capable of sending it.
        #[cfg(debug_assertions)]
        #[serde(default)]
        debug_replace_heading: Option<bool>,
        #[cfg(debug_assertions)]
        #[serde(default)]
        debug_mutation_kind: Option<String>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildDomRecheckReply<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: &'a str,
        index: u32,
        ordinal: u32,
        state: &'static str,
    }

    // Authenticated parent-only effect command. An approval ID must come
    // from the trusted parent's central policy/consent transaction; it is
    // NOT minted by the host, inferred from page content, or a model field.
    // No caller-provided expression, selector or element text is accepted.
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentDomActionRequest {
        version: u8,
        kind: String,
        session: String,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: String,
        index: u32,
        ordinal: u32,
        action: String,
        approval_id: String,
        #[serde(default)]
        approved_destination: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        option_index: Option<u32>,
        #[serde(default)]
        option_ordinal: Option<u32>,
        #[serde(default)]
        form_index: Option<u32>,
        #[serde(default)]
        form_ordinal: Option<u32>,
        #[serde(default)]
        delta_y: Option<i32>,
        #[serde(default)]
        payload_sha256: Option<String>,
    }

    /// Read-only, short-lived original-node capture, issued by the same
    /// attested parent/host exclusive turn as native actions. There is no
    /// selector, URL, body or script argument from the caller.
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentDomFormCaptureRequest {
        version: u8,
        kind: String,
        session: String,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: String,
        index: u32,
        ordinal: u32,
        form_index: u32,
        form_ordinal: u32,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentDomLinkCaptureRequest {
        version: u8,
        kind: String,
        session: String,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: String,
        index: u32,
        ordinal: u32,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentPopupCaptureRequest {
        version: u8,
        kind: String,
        session: String,
        check_sequence: u64,
        page_generation: u64,
        expected_url: String,
    }
    #[derive(Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildPopupCaptureReply<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        check_sequence: u64,
        page_generation: u64,
        state: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        intent_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_sha256: Option<String>,
        // Required on CAPTURED; absent on DENIED. Parent must fail closed
        // on a missing, zero or out-of-range value for a captured intent.
        #[serde(skip_serializing_if = "Option::is_none")]
        remaining_lifetime_ms: Option<u64>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentDomScreenshotRequest {
        version: u8,
        kind: String,
        session: String,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: String,
    }

    #[derive(Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildDomScreenshotReply<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: &'a str,
        state: &'static str,
        format: &'static str,
        width: u32,
        height: u32,
        captured_at_ms: u64,
        sha256: Option<String>,
        bytes_base64: Option<String>,
    }

    #[derive(Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildDomFormCaptureReply<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: &'a str,
        index: u32,
        ordinal: u32,
        form_index: u32,
        form_ordinal: u32,
        state: &'static str,
        method: Option<&'static str>,
        encoding: Option<&'static str>,
        destination: Option<String>,
        body: Option<String>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildDomLinkCaptureReply<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: &'a str,
        index: u32,
        ordinal: u32,
        state: &'static str,
        destination: Option<String>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildDomActionReply<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        check_sequence: u64,
        observation_id: u64,
        page_generation: u64,
        source_id: &'a str,
        index: u32,
        ordinal: u32,
        action: &'a str,
        approval_id: &'a str,
        state: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        stale_reason: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        target_url_sha256: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload_sha256: Option<&'a str>,
    }

    fn dom_recheck_reply(
        request: &ParentDomRecheckRequest,
        accepted: bool,
    ) -> ChildDomRecheckReply<'_> {
        ChildDomRecheckReply {
            version: 2,
            kind: "element-recheck",
            session: &request.session,
            check_sequence: request.check_sequence,
            observation_id: request.observation_id,
            page_generation: request.page_generation,
            source_id: &request.source_id,
            index: request.index,
            ordinal: request.ordinal,
            state: if accepted { "ACCEPTED" } else { "STALE" },
        }
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ProductionDomElement {
        index: u32,
        role: String,
        depth: u8,
        heading_level: Option<u8>,
        // Defaults preserve pre-state fixture JSON; newly emitted production
        // observations always carry the full six-field schema. None serializes
        // as JSON null for an irrelevant or unrecognized closed state.
        #[serde(default)]
        visible: bool,
        #[serde(default)]
        enabled: bool,
        #[serde(default)]
        checked: Option<bool>,
        #[serde(default)]
        selected: Option<bool>,
        #[serde(default)]
        expanded: Option<bool>,
        #[serde(default)]
        control_type: Option<String>,
        #[serde(default)]
        required: Option<bool>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ProductionDomResult {
        version: u8,
        visited: u32,
        truncated: bool,
        omitted_fields: u32,
        elements: Vec<ProductionDomElement>,
    }

    const DOM_IDENTITY_OBJECT_ID_LIMIT: usize = 256;

    // Runtime.evaluate retains one object containing the fixed probe's
    // snapshot, MutationObserver and exact Node objects. The object ID is an
    // opaque CDP handle, not a tree index, selector or a page-derived string.
    // It stays native-only and is never included in ChildDomReply.
    struct NativeDomObservation {
        snapshot: ProductionDomResult,
        root_object_id: String,
    }

    #[derive(Clone)]
    struct NativeDomNodeRef {
        observation_id: u64,
        page_generation: u64,
        index: u32,
        slot: usize,
        root_object_id: String,
    }

    #[derive(Clone, Default)]
    struct NativeDomActionPermissions {
        type_or_clear: bool,
        checkbox: bool,
        select: bool,
        option: bool,
        form: bool,
        submit: bool,
        scroll: bool,
    }

    #[derive(Default)]
    struct NativeDomIdentity {
        observation_id: u64,
        page_generation: u64,
        root_object_id: Option<String>,
        screenshot_safe: bool,
        indices: Vec<u32>,
        click_allowed: Vec<bool>,
        action_allowed: Vec<NativeDomActionPermissions>,
        #[cfg(debug_assertions)]
        debug_mutation_used: bool,
    }

    impl NativeDomIdentity {
        fn invalidate(&mut self, observation_id: u64, page_generation: u64) {
            // A new authenticated observation revokes every earlier reference
            // even if the same physical element is still in the document.
            self.observation_id = observation_id;
            self.page_generation = page_generation;
            self.root_object_id = None;
            self.screenshot_safe = false;
            self.indices.clear();
            self.click_allowed.clear();
            self.action_allowed.clear();
        }

        fn bind(&mut self, captured: &NativeDomObservation) -> Result<(), &'static str> {
            if self.observation_id == 0
                || self.page_generation == 0
                || captured.snapshot.elements.is_empty()
                || captured.snapshot.elements.len() > PRODUCTION_DOM_MAX_ELEMENTS
                || !valid_dom_object_id(&captured.root_object_id)
            {
                return Err("observation-identity-invalid");
            }
            self.indices = captured
                .snapshot
                .elements
                .iter()
                .map(|item| item.index)
                .collect();
            self.click_allowed = captured
                .snapshot
                .elements
                .iter()
                .map(|item| item.visible && item.enabled && item.role == "link")
                .collect();
            self.action_allowed = captured
                .snapshot
                .elements
                .iter()
                .map(|item| {
                    let enabled_visible = item.visible && item.enabled;
                    NativeDomActionPermissions {
                        type_or_clear: enabled_visible
                            && (item.role == "textbox"
                                && item.control_type.as_deref() == Some("textarea")
                                || item.role == "input"
                                    && matches!(
                                        item.control_type.as_deref(),
                                        Some("text" | "email" | "tel" | "search")
                                    )),
                        checkbox: enabled_visible
                            && item.role == "checkbox"
                            && item.control_type.as_deref() == Some("checkbox"),
                        select: enabled_visible
                            && item.role == "select"
                            && item.control_type.as_deref() == Some("select"),
                        // Browser-native OPTION rects are often zero while the
                        // parent SELECT is closed. Never infer option value or
                        // index; only the exact separately captured object.
                        option: item.role == "option" && item.enabled,
                        form: item.role == "form",
                        submit: enabled_visible
                            && matches!(item.role.as_str(), "button" | "input")
                            && item.control_type.as_deref() == Some("submit"),
                        scroll: item.visible && item.role != "option",
                    }
                })
                .collect();
            self.root_object_id = Some(captured.root_object_id.clone());
            // Sensitive/unsupported controls suppressed by the fixed
            // structural probe make whole-viewport capture ineligible.
            // An independent human consent is still required even when true.
            self.screenshot_safe =
                !captured.snapshot.truncated && captured.snapshot.omitted_fields == 0;
            Ok(())
        }

        fn reference(&self, index: u32) -> Result<NativeDomNodeRef, &'static str> {
            let slot = self
                .indices
                .iter()
                .position(|observed| *observed == index)
                .ok_or("observation-element-stale")?;
            let root_object_id = self
                .root_object_id
                .as_ref()
                .ok_or("observation-element-stale")?;
            Ok(NativeDomNodeRef {
                observation_id: self.observation_id,
                page_generation: self.page_generation,
                index,
                slot,
                root_object_id: root_object_id.clone(),
            })
        }

        fn reference_at(&self, index: u32, ordinal: u32) -> Result<NativeDomNodeRef, &'static str> {
            let slot = usize::try_from(ordinal).map_err(|_| "observation-element-stale")?;
            if self.indices.get(slot) != Some(&index) {
                return Err("observation-element-stale");
            }
            let reference = self.reference(index)?;
            if reference.slot != slot {
                return Err("observation-element-stale");
            }
            Ok(reference)
        }

        fn may_click(&self, reference: &NativeDomNodeRef) -> bool {
            self.click_allowed.get(reference.slot) == Some(&true)
        }

        fn may_control(
            &self,
            action: &str,
            target: &NativeDomNodeRef,
            option: Option<&NativeDomNodeRef>,
        ) -> bool {
            let Some(permitted) = self.action_allowed.get(target.slot) else {
                return false;
            };
            match action {
                "type" | "clear" => permitted.type_or_clear && option.is_none(),
                "check" | "uncheck" => permitted.checkbox && option.is_none(),
                "scroll" => permitted.scroll && option.is_none(),
                "select" => {
                    permitted.select
                        && option.is_some_and(|ref_option| {
                            ref_option.slot != target.slot
                                && ref_option.root_object_id == target.root_object_id
                                && ref_option.observation_id == target.observation_id
                                && ref_option.page_generation == target.page_generation
                                && self
                                    .action_allowed
                                    .get(ref_option.slot)
                                    .is_some_and(|allowed| allowed.option)
                        })
                }
                _ => false,
            }
        }

        fn may_submit(&self, submitter: &NativeDomNodeRef, form: &NativeDomNodeRef) -> bool {
            self.action_allowed
                .get(submitter.slot)
                .is_some_and(|allowed| allowed.submit)
                && self
                    .action_allowed
                    .get(form.slot)
                    .is_some_and(|allowed| allowed.form)
                && submitter.slot != form.slot
                && submitter.root_object_id == form.root_object_id
                && submitter.observation_id == form.observation_id
                && submitter.page_generation == form.page_generation
        }

        // Only an exact currently retained object + ordinal can be presented
        // to the native read-only DOM_NODE_RECHECK_JS. That fixed function
        // rejects document mutations and detached nodes before returning the
        // retained Node object. No model-facing caller or action is wired yet.
        fn check_reference<'a>(
            &'a self,
            reference: &NativeDomNodeRef,
            observation_id: u64,
            page_generation: u64,
        ) -> Result<(&'a str, usize), &'static str> {
            if observation_id == 0
                || page_generation == 0
                || self.observation_id != observation_id
                || reference.observation_id != observation_id
                || self.page_generation != page_generation
                || reference.page_generation != page_generation
                || self.indices.get(reference.slot) != Some(&reference.index)
                || self.root_object_id.as_deref() != Some(reference.root_object_id.as_str())
            {
                return Err("observation-element-stale");
            }
            Ok((
                self.root_object_id.as_deref().expect("checked above"),
                reference.slot,
            ))
        }
    }

    fn valid_dom_object_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= DOM_IDENTITY_OBJECT_ID_LIMIT
            && id.bytes().all(|c| c.is_ascii_graphic())
    }

    fn parse_dom_identity_root(raw: &str) -> Result<String, &'static str> {
        if raw.len() > 2048 {
            return Err("observation-identity-bounds");
        }
        let response: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "observation-identity-invalid")?;
        if response.get("exceptionDetails").is_some()
            || response.pointer("/result/type").and_then(|v| v.as_str()) != Some("object")
        {
            return Err("observation-identity-invalid");
        }
        let id = response
            .pointer("/result/objectId")
            .and_then(|v| v.as_str())
            .ok_or("observation-identity-invalid")?;
        if !valid_dom_object_id(id) {
            return Err("observation-identity-bounds");
        }
        Ok(id.to_owned())
    }

    fn parse_dom_identity_snapshot(raw: &str) -> Result<ProductionDomResult, &'static str> {
        if raw.len() > PRODUCTION_DOM_FRAME_LIMIT {
            return Err("observation-identity-bounds");
        }
        let response: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "observation-identity-invalid")?;
        if response.get("exceptionDetails").is_some() {
            return Err("observation-identity-invalid");
        }
        let value = response
            .pointer("/result/value")
            .ok_or("observation-identity-invalid")?;
        let snapshot = value
            .get("snapshot")
            .ok_or("observation-identity-invalid")?;
        let count = value
            .get("nodeCount")
            .and_then(|count| count.as_u64())
            .ok_or("observation-identity-invalid")?;
        let verified = verify_production_dom(&snapshot.to_string())?;
        if count != verified.elements.len() as u64 {
            return Err("observation-identity-invalid");
        }
        Ok(verified)
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildDomReply<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        observation_id: u64,
        page_generation: u64,
        source_id: &'a str,
        terminal: &'static str,
        reason: &'static str,
        truncated: bool,
        visited: u32,
        // A bounded count of wholly omitted sensitive/editable DOM nodes.
        // This is metadata only; no field type, value or name is returned.
        omitted_fields: u32,
        elements: &'a [ProductionDomElement],
    }

    fn production_dom_source_id(raw_url: &str) -> Result<String, &'static str> {
        // Reject all query strings and fragments, including blank ones:
        // exposing their raw bytes or their derived DOM labels is forbidden.
        let parsed = reqwest::Url::parse(raw_url).map_err(|_| "observation-source-invalid")?;
        if !production_broker_url(raw_url)
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("observation-source-denied");
        }
        Ok(format!("{:x}", Sha256::digest(raw_url.as_bytes())))
    }

    fn validate_dom_request(
        frame: &[u8],
        session: &str,
        last_observation_id: u64,
        current_generation: u64,
        initial_url: &str,
    ) -> Result<ParentDomRequest, &'static str> {
        if frame.is_empty() || frame.len() > 1024 {
            return Err("observation-request-bounds");
        }
        let request: ParentDomRequest =
            serde_json::from_slice(frame).map_err(|_| "observation-request-invalid")?;
        if request.version != 2
            || request.kind != "observe-dom"
            || request.session != session
            || request.observation_id == 0
            || request.observation_id > PRODUCTION_DOM_MAX_REQUESTS
            || request.observation_id != last_observation_id.saturating_add(1)
        {
            return Err("observation-session-or-id-denied");
        }
        if request.page_generation == 0 || request.page_generation != current_generation {
            return Err("observation-page-stale");
        }
        let source_id = production_dom_source_id(initial_url)?;
        if request.source_id != source_id {
            return Err("observation-source-mismatch");
        }
        #[cfg(debug_assertions)]
        if request.debug_baseline_probe.is_some()
            && (request.debug_baseline_probe != Some(true)
                || initial_url != "https://127.0.0.1/")
        {
            return Err("observation-debug-probe-not-owned-fixture");
        }
        Ok(request)
    }

    fn valid_dom_source_token(token: &str) -> bool {
        token.len() == 64
            && token
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }

    // Invalid authentication, schema, and sequence terminate the sealed
    // channel. A valid, in-order check for an obsolete page/observation or
    // unmatched element returns STALE without ever dispatching COM.
    fn validate_dom_recheck_request(
        frame: &[u8],
        session: &str,
        last_check_sequence: u64,
        latest_observation_id: u64,
        current_generation: u64,
        initial_url: &str,
        identities: &NativeDomIdentity,
    ) -> Result<(ParentDomRecheckRequest, Option<NativeDomNodeRef>), &'static str> {
        if frame.is_empty() || frame.len() > 1024 {
            return Err("recheck-request-bounds");
        }
        let request: ParentDomRecheckRequest =
            serde_json::from_slice(frame).map_err(|_| "recheck-request-invalid")?;
        if request.version != 2
            || request.kind != "recheck-element"
            || request.session != session
            || request.check_sequence == 0
            || request.check_sequence > PRODUCTION_DOM_MAX_CHECKS
            || request.check_sequence != last_check_sequence.saturating_add(1)
            || request.observation_id == 0
            || request.page_generation == 0
            || request.index == 0
            || request.index > PRODUCTION_DOM_MAX_VISITS
            || request.ordinal >= PRODUCTION_DOM_MAX_ELEMENTS as u32
            || !valid_dom_source_token(&request.source_id)
        {
            return Err("recheck-session-sequence-or-bounds-denied");
        }
        #[cfg(debug_assertions)]
        if request.debug_replace_heading.is_some()
            && (request.debug_replace_heading != Some(true) || initial_url != "https://127.0.0.1/")
        {
            return Err("debug-dom-replacement-not-owned-fixture");
        }
        #[cfg(debug_assertions)]
        if let Some(kind) = &request.debug_mutation_kind {
            if request.debug_replace_heading.is_some()
                || initial_url != "https://127.0.0.1/"
                || !matches!(kind.as_str(), "unrelated" | "replace-link" | "href-change"
                    | "head-change" | "head-attr-value" | "hide-ancestor"
                    | "form-mutation" | "form-attr-value" | "link-text")
            {
                return Err("debug-link-mutation-kind-or-owned-origin-denied");
            }
        }
        let actual_source_id = production_dom_source_id(initial_url)?;
        let reference = if request.observation_id != latest_observation_id
            || request.page_generation != current_generation
            || request.source_id != actual_source_id
        {
            None
        } else {
            identities
                .reference_at(request.index, request.ordinal)
                .ok()
                .filter(|reference| {
                    identities
                        .check_reference(reference, request.observation_id, request.page_generation)
                        .is_ok()
                })
        };
        Ok((request, reference))
    }

    fn valid_dom_action_text(text: &str) -> bool {
        !text.is_empty()
            && text.len() <= 256
            && text.chars().all(|c| {
                !c.is_control()
                    && !matches!(
                        c as u32,
                        0x061c | 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069
                    )
            })
    }

    fn consume_dom_approval_id(
        used_approval_ids: &mut HashSet<String>,
        approval_id: &str,
    ) -> Result<(), &'static str> {
        if used_approval_ids.len() >= PRODUCTION_DOM_MAX_CHECKS as usize
            || !used_approval_ids.insert(approval_id.to_owned())
        {
            return Err("action-approval-replayed-or-exhausted");
        }
        Ok(())
    }

    // The parent independently computes this digest from its already
    // authorized, action-specific parameters. Neither the raw TYPE text nor
    // a live OPTION value ever appears in the terminal response.
    fn validated_dom_action_payload_digest(
        request: &ParentDomActionRequest,
    ) -> Result<Option<String>, &'static str> {
        let no_text = request.text.is_none();
        let no_option = request.option_index.is_none() && request.option_ordinal.is_none();
        let no_form = request.form_index.is_none() && request.form_ordinal.is_none();
        let no_delta = request.delta_y.is_none();
        let canonical = match request.action.as_str() {
            "click"
                if no_text
                    && no_option
                    && no_form
                    && no_delta
                    && request.payload_sha256.is_none() =>
            {
                return Ok(None);
            }
            "popup-click" if no_text && no_option && no_form && no_delta => {
                "popup-click".to_owned()
            }
            "type" if no_option && no_form && no_delta => {
                let text = request
                    .text
                    .as_deref()
                    .filter(|text| valid_dom_action_text(text))
                    .ok_or("action-payload-denied")?;
                format!("type\0{text}")
            }
            "clear" if no_text && no_option && no_form && no_delta => "clear".to_owned(),
            "select" if no_text && no_form && no_delta => {
                let index = request.option_index.ok_or("action-payload-denied")?;
                let ordinal = request.option_ordinal.ok_or("action-payload-denied")?;
                if index == 0
                    || index > PRODUCTION_DOM_MAX_VISITS
                    || ordinal >= PRODUCTION_DOM_MAX_ELEMENTS as u32
                {
                    return Err("action-payload-denied");
                }
                format!("select:{index}:{ordinal}")
            }
            "submit" if no_text && no_option && no_delta => {
                let index = request.form_index.ok_or("action-payload-denied")?;
                let ordinal = request.form_ordinal.ok_or("action-payload-denied")?;
                if index == 0
                    || index > PRODUCTION_DOM_MAX_VISITS
                    || ordinal >= PRODUCTION_DOM_MAX_ELEMENTS as u32
                {
                    return Err("action-payload-denied");
                }
                format!("submit:{index}:{ordinal}")
            }
            "check" if no_text && no_option && no_form && no_delta => "check".to_owned(),
            "uncheck" if no_text && no_option && no_form && no_delta => "uncheck".to_owned(),
            "scroll" if no_text && no_option && no_form => {
                let delta = request.delta_y.ok_or("action-payload-denied")?;
                if !matches!(delta, -120 | 120) {
                    return Err("action-payload-denied");
                }
                format!("scroll:{delta}")
            }
            _ => return Err("action-payload-denied"),
        };
        let expected = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        if request.payload_sha256.as_deref() != Some(expected.as_str()) {
            return Err("action-payload-digest-mismatch");
        }
        Ok(Some(expected))
    }

    fn validate_dom_action_request(
        frame: &[u8],
        session: &str,
        last_check_sequence: u64,
        latest_observation_id: u64,
        current_generation: u64,
        initial_url: &str,
        identities: &NativeDomIdentity,
    ) -> Result<(ParentDomActionRequest, Option<NativeDomNodeRef>), &'static str> {
        if frame.is_empty() || frame.len() > 1024 {
            return Err("action-request-bounds");
        }
        let request: ParentDomActionRequest =
            serde_json::from_slice(frame).map_err(|_| "action-request-invalid")?;
        if request.version != 2
            || request.kind != "act-element"
            || request.approval_id.len() != 48
            || !request
                .approval_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("action-not-authorized-or-kind-denied");
        }
        // Only a centrally approved ORIGINAL link may carry a successor
        // destination. Its raw exact URL is checked again against the fixed
        // retained Node immediately before that Node's sole activation.
        if request.action == "click" {
            let destination = request.approved_destination.as_deref()
                .ok_or("action-original-link-destination-unapproved")?;
            let target = reqwest::Url::parse(destination)
                .map_err(|_| "action-original-link-destination-invalid")?;
            let source = reqwest::Url::parse(initial_url)
                .map_err(|_| "action-original-link-source-invalid")?;
            if destination.is_empty() || destination.len() > 2048
                || !production_broker_url(destination)
                || target.origin() != source.origin()
                || target.as_str() != destination || target == source
                || target.query().is_some() || target.fragment().is_some()
            {
                return Err("action-original-link-destination-denied");
            }
        } else if request.approved_destination.is_some() {
            return Err("action-link-approval-reused-for-another-operation");
        }
        if request.action == "submit" {
            // Reject even explicit nulls for disallowed sibling payloads:
            // serde Option alone treats them like absent properties. A Submit
            // frame has exactly two original FORM identity fields + its hash.
            let document: serde_json::Value =
                serde_json::from_slice(frame).map_err(|_| "action-request-invalid")?;
            let fields = document.as_object().ok_or("action-request-invalid")?;
            if ["text", "optionIndex", "optionOrdinal", "deltaY"]
                .iter()
                .any(|name| fields.contains_key(*name))
            {
                return Err("action-submit-extra-parameter-denied");
            }
        }
        validated_dom_action_payload_digest(&request)?;
        // Reuse every existing exact-node protocol invariant, including
        // strict nonce, source digest, monotonic sequence, observation epoch,
        // original visit index, and serialized ordinal. No separate selector
        // or reassociation rule is permitted in the action path.
        let check_frame = json!({
            "version": request.version,
            "kind": "recheck-element",
            "session": request.session,
            "checkSequence": request.check_sequence,
            "observationId": request.observation_id,
            "pageGeneration": request.page_generation,
            "sourceId": request.source_id,
            "index": request.index,
            "ordinal": request.ordinal,
        })
        .to_string();
        let (_, reference) = validate_dom_recheck_request(
            check_frame.as_bytes(),
            session,
            last_check_sequence,
            latest_observation_id,
            current_generation,
            initial_url,
            identities,
        )?;
        if request.action == "submit" {
            // Unlike read-only recheck, a Submit envelope MUST bind both
            // actionable identities during frame validation, before any
            // approval is consumed or COM action is scheduled. A syntactically
            // valid forged index normally yields None (STALE) from the shared
            // read-only recheck; accepting that as a valid Submit frame could
            // defer a forged target until after the effect boundary.
            let submitter = reference
                .as_ref()
                .ok_or("action-submit-original-submitter-stale")?;
            let form = identities
                .reference_at(
                    request.form_index.ok_or("action-submit-form-missing")?,
                    request.form_ordinal.ok_or("action-submit-form-missing")?,
                )
                .map_err(|_| "action-submit-original-form-stale")?;
            identities
                .check_reference(&form, request.observation_id, request.page_generation)
                .map_err(|_| "action-submit-original-form-stale")?;
            if !identities.may_submit(submitter, &form) {
                return Err("action-submit-original-roles-denied");
            }
        }
        Ok((request, reference))
    }

    // A RemoteObject is acceptable ONLY if CDP confirms an actual DOM Node
    // identity. Generic JS objects, JSON booleans, null, exceptions and
    // error descriptions cannot prove the original node survived.
    fn parse_dom_node_recheck_response(raw: &str) -> bool {
        if raw.is_empty() || raw.len() > 2048 {
            return false;
        }
        let Ok(response) = serde_json::from_str::<serde_json::Value>(raw) else {
            return false;
        };
        response.get("exceptionDetails").is_none()
            && response.pointer("/result/type").and_then(|v| v.as_str()) == Some("object")
            && response.pointer("/result/subtype").and_then(|v| v.as_str()) == Some("node")
            && response.pointer("/result/value").is_none()
            && response
                .pointer("/result/objectId")
                .and_then(|v| v.as_str())
                .is_some_and(valid_dom_object_id)
    }

    // The only positive response is a closed boolean emitted *after* the
    // fixed activation function reached its single click call. This does not
    // prove navigation or server writes: it means DISPATCHED, not CONFIRMED.
    type DomActionResult = (bool, Option<String>, Option<&'static str>);

    // Only eight predetermined native categories survive a failed DOM script.
    // A renderer can return no text, selector, page value or arbitrary reason.
    fn closed_dom_stale_reason(raw: &str) -> Option<&'static str> {
        match raw {
            "binding-missing" => Some("binding-missing"),
            "page-changed" => Some("page-changed"),
            "snapshot-changed" => Some("snapshot-changed"),
            "node-detached" => Some("node-detached"),
            "node-changed" => Some("node-changed"),
            "destination-changed" => Some("destination-changed"),
            "mutation-observed" => Some("mutation-observed"),
            "recheck-rejected" => Some("recheck-rejected"),
            _ => None,
        }
    }

    fn parse_dom_activation_response(
        raw: &str,
        expected_url: &str,
    ) -> Result<DomActionResult, &'static str> {
        parse_dom_activation_response_mode(raw, expected_url, false)
    }

    fn parse_dom_popup_activation_response(
        raw: &str,
        expected_url: &str,
    ) -> Result<DomActionResult, &'static str> {
        parse_dom_activation_response_mode(raw, expected_url, true)
    }

    fn parse_dom_activation_response_mode(
        raw: &str,
        expected_url: &str,
        popup: bool,
    ) -> Result<DomActionResult, &'static str> {
        if raw.is_empty() || raw.len() > 4096 {
            return Err("action-com-response-unknown");
        }
        let Ok(response) = serde_json::from_str::<serde_json::Value>(raw) else {
            return Err("action-com-response-unknown");
        };
        if response.get("exceptionDetails").is_some()
            || response.pointer("/result/type").and_then(|v| v.as_str()) != Some("object")
            || response.pointer("/result/objectId").is_some()
        {
            return Err("action-com-response-unknown");
        }
        let value = response
            .pointer("/result/value")
            .and_then(|v| v.as_object())
            .ok_or("action-com-response-unknown")?;
        if value.len() != 2 && value.len() != 3 {
            return Err("action-com-response-unknown");
        }
        let dispatched = value
            .get("dispatched")
            .and_then(|v| v.as_bool())
            .ok_or("action-com-response-unknown")?;
        if !dispatched {
            let reason = value.get("staleReason").and_then(|v| v.as_str())
                .and_then(closed_dom_stale_reason)
                .ok_or("action-com-response-unknown")?;
            if value.len() != 3 || !value.get("targetHref")
                .is_some_and(serde_json::Value::is_null) {
                return Err("action-com-response-unknown");
            }
            return Ok((false, None, Some(reason)));
        }
        if value.len() != 2 || value.contains_key("staleReason") {
            return Err("action-com-response-unknown");
        }
        let raw_target = value
            .get("targetHref")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && s.len() <= 2048)
            .ok_or("action-com-response-unknown")?;
        let target = reqwest::Url::parse(raw_target).map_err(|_| "action-com-response-unknown")?;
        let source =
            reqwest::Url::parse(expected_url).map_err(|_| "action-com-response-unknown")?;
        if target.scheme() != "https"
            || source.scheme() != "https"
            || (!popup && target.origin() != source.origin())
            || target.username() != ""
            || target.password().is_some()
            || source.port_or_known_default() != Some(443)
            || target.port_or_known_default() != Some(443)
            || target.as_str().bytes().any(|b| b == b'?' || b == b'#')
            || target.query().is_some()
            || target.fragment().is_some()
            || (!popup && target == source)
            || (popup && (target.path() != "/" || target.as_str() != raw_target))
        {
            // The DOM click may already have dispatched. Never recast an
            // unknown action as a definitely denied/no-effect gesture.
            return Err("action-com-response-unknown");
        }
        // This sensitive href is never sent through the parent protocol, UI
        // or receipts; only the normalized destination digest survives.
        Ok((
            true,
            Some(format!("{:x}", Sha256::digest(target.as_str().as_bytes()))),
            None,
        ))
    }

    fn parse_dom_control_action_response(raw: &str) -> Result<bool, &'static str> {
        if raw.is_empty() || raw.len() > 2048 {
            return Err("action-com-response-unknown");
        }
        let response: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "action-com-response-unknown")?;
        if response.get("exceptionDetails").is_some()
            || response.pointer("/result/type").and_then(|v| v.as_str()) != Some("object")
            || response.pointer("/result/objectId").is_some()
        {
            return Err("action-com-response-unknown");
        }
        let value = response
            .pointer("/result/value")
            .and_then(|v| v.as_object())
            .ok_or("action-com-response-unknown")?;
        if value.len() != 1 && value.len() != 2 {
            return Err("action-com-response-unknown");
        }
        let dispatched = value
            .get("dispatched")
            .and_then(|v| v.as_bool())
            .ok_or("action-com-response-unknown")?;
        if !dispatched && value.len() == 1 {
            return Ok(false);
        }
        if dispatched
            && value.len() == 2
            && value.get("observed").and_then(|v| v.as_bool()) == Some(true)
        {
            // Only local DOM readback of the ORIGINAL retained node, not an
            // independent server effect; parent remains DISPATCHED/UNKNOWN.
            return Ok(true);
        }
        Err("action-postcondition-unconfirmed")
    }

    fn parse_dom_control_postcondition_response(raw: &str) -> Result<bool, &'static str> {
        if raw.is_empty() || raw.len() > 512 {
            return Err("action-second-com-postcondition-bounds");
        }
        let response: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "action-second-com-invalid")?;
        if response.as_object().is_none_or(|obj| obj.len() != 1)
            || response.pointer("/result/type").and_then(|v| v.as_str()) != Some("boolean")
            || response.pointer("/result/objectId").is_some()
            || response.pointer("/result/value").and_then(|v| v.as_bool()) != Some(true)
        {
            return Err("action-original-node-second-com-postcondition-unconfirmed");
        }
        Ok(true)
    }

    fn parse_dom_form_capture_response(
        raw: &str,
    ) -> Result<Option<(String, String)>, &'static str> {
        if raw.is_empty() || raw.len() > 8192 {
            return Err("form-capture-com-result-bounds");
        }
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "form-capture-com-invalid")?;
        if value.get("exceptionDetails").is_some()
            || value.pointer("/result/objectId").is_some()
            || value.pointer("/result/type").and_then(|v| v.as_str()) != Some("object")
        {
            return Err("form-capture-com-untrusted");
        }
        let fields = match value.pointer("/result/value") {
            Some(serde_json::Value::Null) => return Ok(None),
            Some(serde_json::Value::Object(fields)) if fields.len() == 4 => fields,
            _ => return Err("form-capture-com-shape"),
        };
        if fields.get("method").and_then(|v| v.as_str()) != Some("POST")
            || fields.get("encoding").and_then(|v| v.as_str())
                != Some("application/x-www-form-urlencoded")
        {
            return Err("form-capture-method-or-encoding-denied");
        }
        let destination = fields
            .get("destination")
            .and_then(|v| v.as_str())
            .ok_or("form-capture-destination-missing")?;
        let body = fields
            .get("body")
            .and_then(|v| v.as_str())
            .ok_or("form-capture-body-missing")?;
        if destination.len() > 2048
            || body.is_empty()
            || body.len() > 2048
            || !body.is_ascii()
            || body.bytes().any(|v| v.is_ascii_control())
            || !body.as_bytes().iter().all(|v| {
                v.is_ascii_alphanumeric()
                    || matches!(*v, b'%' | b'+' | b'&' | b'=' | b'-' | b'.' | b'_' | b'*')
            })
        {
            return Err("form-capture-body-or-destination-bounds");
        }
        let url = reqwest::Url::parse(destination).map_err(|_| "form-capture-url-invalid")?;
        if url.scheme() != "https"
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.as_str() != destination
        {
            return Err("form-capture-url-denied");
        }
        Ok(Some((destination.to_owned(), body.to_owned())))
    }

    fn parse_dom_link_capture_response(raw: &str) -> Result<Option<String>, &'static str> {
        if raw.is_empty() || raw.len() > 4096 {
            return Err("link-capture-com-bounds");
        }
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "link-capture-com-invalid")?;
        if value.get("exceptionDetails").is_some()
            || value.pointer("/result/objectId").is_some()
            || value.pointer("/result/type").and_then(|v| v.as_str()) != Some("object")
        {
            return Err("link-capture-com-untrusted");
        }
        let fields = match value.pointer("/result/value") {
            Some(serde_json::Value::Null) => return Ok(None),
            Some(serde_json::Value::Object(fields)) if fields.len() == 1 => fields,
            _ => return Err("link-capture-com-shape"),
        };
        let destination = fields
            .get("destination")
            .and_then(|v| v.as_str())
            .ok_or("link-capture-destination-missing")?;
        let url = reqwest::Url::parse(destination).map_err(|_| "link-capture-url-invalid")?;
        if destination.is_empty() || destination.len() > 2048
            || !production_broker_url(destination)
            || url.query().is_some() || url.fragment().is_some()
            || url.as_str() != destination
        {
            return Err("link-capture-url-denied");
        }
        Ok(Some(destination.to_owned()))
    }

    #[cfg(debug_assertions)]
    fn parse_dom_debug_replacement_response(raw: &str) -> bool {
        if raw.is_empty() || raw.len() > 2048 {
            return false;
        }
        let Ok(response) = serde_json::from_str::<serde_json::Value>(raw) else {
            return false;
        };
        response.get("exceptionDetails").is_none()
            && response.pointer("/result/type").and_then(|v| v.as_str()) == Some("boolean")
            && response.pointer("/result/value").and_then(|v| v.as_bool()) == Some(true)
            && response.pointer("/result/objectId").is_none()
    }

    fn verify_production_dom(raw: &str) -> Result<ProductionDomResult, &'static str> {
        if raw.len() > PRODUCTION_DOM_FRAME_LIMIT {
            return Err("observation-result-oversize");
        }
        let result: ProductionDomResult =
            serde_json::from_str(raw).map_err(|_| "observation-result-invalid")?;
        if result.version != 2
            || result.visited == 0
            || result.visited > PRODUCTION_DOM_MAX_VISITS
            || result.elements.len() > PRODUCTION_DOM_MAX_ELEMENTS
            || result.omitted_fields > result.visited
            || (result.omitted_fields != 0 && !result.truncated)
        {
            return Err("observation-result-bounds");
        }
        let mut prev = 0;
        for item in &result.elements {
            if item.index <= prev || item.index > result.visited || item.depth > 16 {
                return Err("observation-element-bounds");
            }
            prev = item.index;
            if !matches!(
                item.role.as_str(),
                "main"
                    | "navigation"
                    | "article"
                    | "heading"
                    | "link"
                    | "button"
                    | "image"
                    | "paragraph"
                    | "listitem"
                    | "form"
                    | "input"
                    | "checkbox"
                    | "radio"
                    | "select"
                    | "textbox"
                    | "option"
                    | "label"
            ) {
                return Err("observation-role-denied");
            }
            if item.role == "heading" {
                if !matches!(item.heading_level, Some(1..=6)) {
                    return Err("observation-heading-invalid");
                }
            } else if item.heading_level.is_some() {
                return Err("observation-heading-invalid");
            }
            // A page cannot smuggle an arbitrary type, accessible name or
            // extra state into the sealed parent response. This vocabulary
            // matches the fixed native JS and parent-side closed enumeration.
            let control = item.control_type.as_deref();
            if control.is_some_and(|kind| {
                !matches!(
                    kind,
                    "text"
                        | "email"
                        | "tel"
                        | "search"
                        | "number"
                        | "checkbox"
                        | "radio"
                        | "button"
                        | "submit"
                        | "reset"
                        | "date"
                        | "time"
                        | "month"
                        | "week"
                        | "color"
                        | "range"
                        | "select"
                        | "textarea"
                )
            }) {
                return Err("observation-control-type-denied");
            }
            let role_type_valid = match item.role.as_str() {
                "checkbox" => control == Some("checkbox") && item.checked.is_some(),
                "radio" => control == Some("radio") && item.checked.is_some(),
                "input" => matches!(
                    control,
                    Some(
                        "text"
                            | "email"
                            | "tel"
                            | "search"
                            | "number"
                            | "button"
                            | "submit"
                            | "reset"
                            | "date"
                            | "time"
                            | "month"
                            | "week"
                            | "color"
                            | "range"
                    )
                ),
                "select" => control == Some("select"),
                "textbox" => control == Some("textarea"),
                // Legacy acceptance BUTTON without controlType remains
                // deserializable. Current production JS always emits it.
                "button" => matches!(control, None | Some("button" | "submit" | "reset")),
                _ => control.is_none(),
            };
            if !role_type_valid {
                return Err("observation-control-role-invalid");
            }
            if (item.checked.is_some() && !matches!(item.role.as_str(), "checkbox" | "radio"))
                || ((item.role == "option") != item.selected.is_some())
                || (item.required.is_some()
                    && !matches!(
                        item.role.as_str(),
                        "input" | "checkbox" | "radio" | "select" | "textbox"
                    ))
            {
                return Err("observation-control-state-invalid");
            }
        }
        Ok(result)
    }

    fn grouped_old_button_from_native_dom(raw: &str) -> Result<u32, &'static str> {
        let summary = verify_production_dom(raw)?;
        if summary.truncated
            || summary.omitted_fields != 0
            || !summary.elements.iter().any(|item| item.role == "main")
        {
            return Err("grouped-old-snapshot-incomplete");
        }
        let mut buttons = summary.elements.iter().filter(|item| item.role == "button");
        let index = buttons.next().ok_or("grouped-old-element-missing")?.index;
        if buttons.next().is_some() {
            return Err("grouped-old-element-ambiguous");
        }
        Ok(index)
    }

    fn grouped_old_binding_is_stale(
        captured_generation: u64,
        captured_index: u64,
        current_generation: u64,
    ) -> bool {
        captured_generation != 0
            && captured_index != 0
            && current_generation != 0
            && captured_generation != current_generation
    }

    // Fixture-only native action admission, invoked with the unique old
    // button's real COM snapshot index. Reject stale bindings *before* any
    // renderer action or general JS can be issued. No stale fallback exists.
    fn authorize_grouped_old_action(
        fault: BrokerFault,
        captured_generation: u64,
        captured_index: u64,
        current_generation: u64,
    ) -> Result<(), &'static str> {
        if !fault.grouped_semantic()
            || captured_generation == 0
            || captured_index == 0
            || current_generation == 0
        {
            return Err("grouped-action-binding-unavailable");
        }
        if grouped_old_binding_is_stale(captured_generation, captured_index, current_generation) {
            Err(if fault == BrokerFault::SnapshotStale {
                "stale-snapshot"
            } else {
                "stale-element"
            })
        } else {
            Ok(())
        }
    }

    fn distinct_broker_writer_eof(error: &io::Error) -> bool {
        // A timeout, parse error, stale reply or generic pipe failure is
        // never evidence of the separately owned broker helper's OS death.
        // The runner independently proves original HANDLE kill, exit 91 and
        // empty helper Job; the host can only prove a real pipe EOF.
        matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
        ) || matches!(error.raw_os_error(), Some(109 | 232))
    }

    fn dom_reply<'a>(
        request: &'a ParentDomRequest,
        result: Option<&'a ProductionDomResult>,
        reason: Option<&'static str>,
    ) -> ChildDomReply<'a> {
        ChildDomReply {
            version: 2,
            kind: "dom-snapshot",
            session: &request.session,
            observation_id: request.observation_id,
            page_generation: request.page_generation,
            source_id: &request.source_id,
            terminal: if result.is_some() && reason.is_none() {
                "completed"
            } else {
                "denied"
            },
            reason: reason.unwrap_or("ok"),
            truncated: result.is_some_and(|v| v.truncated),
            visited: result.map_or(0, |v| v.visited),
            omitted_fields: result.map_or(0, |v| v.omitted_fields),
            elements: result.map_or(&[], |v| v.elements.as_slice()),
        }
    }

    #[derive(Default)]
    struct BrokerStats {
        hook_ready: AtomicBool,
        broken: AtomicBool,
        fault_triggered: AtomicBool,
        intercepted: AtomicU64,
        forwarded: AtomicU64,
        answered: AtomicU64,
        pending: AtomicU64,
        denied: AtomicU64,
        errors: AtomicU64,
        timeouts: AtomicU64,
        cancelled: AtomicU64,
        // Count only responses successfully installed by WebView2 COM. For
        // deferred requests the deferral must also Complete() successfully.
        status_2xx: AtomicU64,
        status_4xx: AtomicU64,
        status_5xx: AtomicU64,
        synthetic_502: AtomicU64,
        synthetic_503: AtomicU64,
        synthetic_504: AtomicU64,
        last_synthetic_status: AtomicU64,
    }

    // Acceptance-only event facts. Events are static labels, bounded, and
    // contain no URLs, user content, tokens, credentials or process arguments.
    #[derive(Default)]
    struct PhaseA {
        triggered: AtomicBool,
        pending_at_trigger: AtomicU64,
        events: Mutex<Vec<&'static str>>,
        stale_page_denied: AtomicU64,
        duplicate_parent_rejected: AtomicU64,
        duplicate_completion_suppressed: AtomicU64,
        dependent_drained: AtomicU64,
        cancelled_pending: AtomicU64,
        suppressed_late: AtomicU64,
        process_failed: AtomicU64,
        browser_exited: AtomicU64,
        native_crash_dispatched: AtomicU64,
        navigation_attempted: AtomicU64,
        // Grouped stale semantics are not inherited from a title event:
        // they require an actual native WebView2 script completion on the
        // old page and a separately checked successor page.
        semantic_snapshot_observed: AtomicBool,
        old_semantic_generation: AtomicU64,
        old_button_index: AtomicU64,
        stale_snapshot_rejected: AtomicBool,
        stale_element_rejected: AtomicBool,
        successor_page_mutation_count: Mutex<Option<u64>>,
        grouped_navigation_requested: AtomicBool,
        grouped_navigation_observed: AtomicBool,
    }
    impl PhaseA {
        fn event(&self, name: &'static str, pending: u64) {
            if !self.triggered.swap(true, Ordering::AcqRel) {
                self.pending_at_trigger.store(pending, Ordering::Release);
            }
            if let Ok(mut events) = self.events.lock() {
                if events.len() < 20 {
                    events.push(name);
                }
            }
        }
        fn note(&self, name: &'static str) {
            if let Ok(mut events) = self.events.lock() {
                if events.len() < 20 {
                    events.push(name);
                }
            }
        }
        fn receipt(&self, fault: BrokerFault, stats: &BrokerStats) -> serde_json::Value {
            json!({
                "scenario": fault.label(),
                "triggered": self.triggered.load(Ordering::Acquire),
                "events": self.events.lock().map(|e| e.clone()).unwrap_or_default(),
                "pendingAtTrigger": self.pending_at_trigger.load(Ordering::Acquire),
                "pendingAtExit": stats.pending.load(Ordering::Acquire),
                "completedResponseCount": stats.answered.load(Ordering::Acquire),
                "suppressedLateCount": self.suppressed_late.load(Ordering::Acquire),
                "stalePageDenied": self.stale_page_denied.load(Ordering::Acquire),
                "duplicateParentRejected": self.duplicate_parent_rejected.load(Ordering::Acquire),
                "duplicateCompletionSuppressed": self.duplicate_completion_suppressed.load(Ordering::Acquire),
                "dependentDrained": self.dependent_drained.load(Ordering::Acquire),
                "cancelledPending": self.cancelled_pending.load(Ordering::Acquire),
                "processFailedEvents": self.process_failed.load(Ordering::Acquire),
                "browserExitedEvents": self.browser_exited.load(Ordering::Acquire),
                "nativeCrashDispatched": self.native_crash_dispatched.load(Ordering::Acquire),
                "nativeNavigationAttempts": self.navigation_attempted.load(Ordering::Acquire),
                "semanticSnapshotObserved": self.semantic_snapshot_observed.load(Ordering::Acquire),
                "staleSnapshotRejected": self.stale_snapshot_rejected.load(Ordering::Acquire),
                "staleElementRejected": self.stale_element_rejected.load(Ordering::Acquire),
                "successorPageMutationCount": self.successor_page_mutation_count
                    .lock().ok().and_then(|v| *v),
                "networkEgressVerified": null
            })
        }
    }

    impl BrokerStats {
        fn note_com_response(&self, payload: &BrokerPayload) {
            let counter = match payload.status {
                200..=299 => &self.status_2xx,
                400..=499 => &self.status_4xx,
                _ => &self.status_5xx,
            };
            counter.fetch_add(1, Ordering::Relaxed);
            if payload.synthetic {
                self.last_synthetic_status
                    .store(u64::from(payload.status), Ordering::Release);
                let exact = match payload.status {
                    502 => Some(&self.synthetic_502),
                    503 => Some(&self.synthetic_503),
                    504 => Some(&self.synthetic_504),
                    _ => None,
                };
                if let Some(exact) = exact {
                    exact.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        fn last_synthetic_status(&self) -> Option<u16> {
            let value = self.last_synthetic_status.load(Ordering::Acquire);
            (value != 0).then_some(value as u16)
        }
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct BrokerRequest<'a> {
        version: u8,
        session: &'a str,
        request_id: u64,
        method: &'static str,
        url: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        resource_class: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        page_generation: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        causal_native_action_id: Option<&'a str>,
    }

    /// Completion is a separate native effect from the parent's response
    /// bytes reaching an anonymous pipe. Sent only after COM SetResponse AND
    /// the same native deferral's Complete() returned successfully.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct BrokerComCompletion<'a> {
        version: u8,
        session: &'a str,
        request_id: u64,
        kind: &'static str,
        status: u16,
        page_generation: u64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct BrokerReply {
        version: u8,
        session: String,
        request_id: u64,
        status: u16,
        content_type: String,
        body_base64: String,
        error: Option<String>,
        #[serde(default)]
        control_turns: Option<bool>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildControlTurnOffer<'a> {
        version: u8,
        kind: &'static str,
        session: &'a str,
        turn_id: u64,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ParentControlTurnChoice {
        version: u8,
        kind: String,
        session: String,
        turn_id: u64,
    }

    #[derive(Clone)]
    struct BrokerTicket {
        id: u64,
        url: String,
        session: String,
        page_generation: u64,
        resource_class: Option<&'static str>,
        native_successor: bool,
        production_ready: Option<ProductionReady>,
    }
    /// This handshake is a child claim, never the authority. The parent must
    /// match every field to ORIGINAL retained Windows process handles, exact
    /// AppContainer SID + zero capabilities + Job, and COM effective UDF
    /// before replying 204. Nothing navigates before that exact reply.
    #[derive(Clone, Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ProductionReady {
        version: u8,
        session: String,
        request_id: u64,
        kind: &'static str,
        effective_udf: String,
        host_pid: u32,
        browser_pid: u32,
        renderer_pid: u32,
    }

    fn native_production_ready(
        environment: &ICoreWebView2Environment,
        core: &ICoreWebView2,
        requested_udf: &Path,
        session: &str,
    ) -> Result<ProductionReady, String> {
        // `.data_directory` is only the requested UDF. The actual COM
        // environment property is the storage authority, not a path guess.
        let env7: ICoreWebView2Environment7 = environment
            .cast()
            .map_err(|_| "effective WebView2 UDF COM interface unavailable")?;
        let mut actual_path = PWSTR::null();
        unsafe { env7.UserDataFolder(&mut actual_path) }
            .map_err(|_| "effective WebView2 UDF query failed")?;
        let actual = PathBuf::from(take_pwstr(actual_path));
        let actual = actual
            .canonicalize()
            .map_err(|_| "effective UDF canonicalization failed")?;
        let expected = requested_udf
            .canonicalize()
            .map_err(|_| "requested UDF canonicalization failed")?;
        if !actual
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy())
        {
            return Err("effective WebView2 UDF does not match isolated session UDF".into());
        }
        let mut browser_pid = 0u32;
        unsafe { core.BrowserProcessId(&mut browser_pid) }
            .map_err(|_| "native WebView2 browser PID query failed")?;
        if browser_pid == 0 {
            return Err("native browser PID unavailable before navigation".into());
        }
        let env8: ICoreWebView2Environment8 = environment
            .cast()
            .map_err(|_| "native WebView2 process role API unavailable")?;
        let infos = unsafe { env8.GetProcessInfos() }
            .map_err(|_| "native WebView2 process role query failed")?;
        let mut count = 0u32;
        unsafe { infos.Count(&mut count) }
            .map_err(|_| "native WebView2 process count unavailable")?;
        if count == 0 || count > 64 {
            return Err("native browser process count outside bound".into());
        }
        let mut renderer = None;
        for idx in 0..count {
            let info = unsafe { infos.GetValueAtIndex(idx) }
                .map_err(|_| "native WebView2 process information unavailable")?;
            let mut kind = COREWEBVIEW2_PROCESS_KIND(0);
            let mut process_id = 0i32;
            unsafe { info.Kind(&mut kind) }
                .map_err(|_| "native WebView2 process role unavailable")?;
            unsafe { info.ProcessId(&mut process_id) }
                .map_err(|_| "native WebView2 process PID unavailable")?;
            if kind == COREWEBVIEW2_PROCESS_KIND_RENDERER && process_id > 0 {
                // Multiple independently active renderers require an explicit
                // per-page owner before model execution. Do not guess first.
                if renderer.replace(process_id as u32).is_some() {
                    return Err("ambiguous multiple WebView2 renderers before navigation".into());
                }
            }
        }
        let renderer_pid = renderer.ok_or("native renderer unavailable before navigation")?;
        if browser_pid == renderer_pid {
            return Err("browser and renderer PID overlap".into());
        }
        Ok(ProductionReady {
            version: 1,
            session: session.into(),
            request_id: 0,
            kind: "ready",
            effective_udf: actual.to_string_lossy().into_owned(),
            host_pid: std::process::id(),
            browser_pid,
            renderer_pid,
        })
    }
    #[derive(Clone, Debug)]
    struct BrokerBinding {
        request_id: u64,
        session: String,
        url: String,
        page_generation: u64,
    }

    #[derive(Debug)]
    struct BrokerPayload {
        status: u16,
        content_type: String,
        body: Vec<u8>,
        synthetic: bool,
        binding: Option<BrokerBinding>,
    }

    impl BrokerPayload {
        fn denied(status: u16) -> Self {
            Self {
                status,
                content_type: "text/plain".to_owned(),
                body: Vec::new(),
                synthetic: true,
                binding: None,
            }
        }
    }

    struct PendingBrokerRequest {
        args: ICoreWebView2WebResourceRequestedEventArgs,
        deferral: ICoreWebView2Deferral,
        environment: ICoreWebView2Environment,
        page_generation: u64,
        session: String,
        url: String,
        production_resource: Option<ProductionResource>,
    }

    thread_local! {
        // COM objects are owned by the Tauri/WebView2 UI apartment, not Send.
        static BROKER_PENDING: RefCell<BTreeMap<u64, PendingBrokerRequest>> = const { RefCell::new(BTreeMap::new()) };
    }

    fn broker_handle(name: &str) -> Result<File, String> {
        let value = std::env::var(name).map_err(|_| format!("missing {name}"))?;
        if value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit()) {
            return Err(format!("invalid {name} encoding"));
        }
        let value = value
            .parse::<usize>()
            .map_err(|_| format!("invalid {name}"))?;
        if value == 0 || value == usize::MAX {
            return Err(format!("invalid {name} handle"));
        }
        let handle = value as HANDLE;
        if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            return Err(format!("{name} is not an anonymous pipe"));
        }
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(format!("{name} inheritance: {}", unsafe { GetLastError() }));
        }
        // The launcher's inherited handle belongs exclusively to the brokered
        // host. Clearing HANDLE_FLAG_INHERIT prevents WebView2 descendants from
        // inheriting the broker channel.
        Ok(unsafe { File::from_raw_handle(handle.cast()) })
    }

    fn broker_pipes() -> Result<(File, File), String> {
        let read_name = "CLACK_TF_BROWSER_BROKER_READ_HANDLE";
        let write_name = "CLACK_TF_BROWSER_BROKER_WRITE_HANDLE";
        let read_value = std::env::var(read_name).map_err(|_| format!("missing {read_name}"))?;
        let write_value = std::env::var(write_name).map_err(|_| format!("missing {write_name}"))?;
        if read_value == write_value {
            return Err("broker pipes must be distinct".into());
        }
        Ok((broker_handle(read_name)?, broker_handle(write_name)?))
    }

    fn broker_write_frame(pipe: &mut File, json: &[u8]) -> io::Result<()> {
        if json.is_empty() || json.len() > BROKER_FRAME_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "broker request frame exceeds cap",
            ));
        }
        pipe.write_all(&(json.len() as u32).to_le_bytes())?;
        pipe.write_all(json)?;
        pipe.flush()
    }

    fn broker_read_exact_bounded(
        pipe: &mut File,
        mut output: &mut [u8],
        deadline: Instant,
    ) -> io::Result<()> {
        while !output.is_empty() {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "broker reply deadline elapsed",
                ));
            }
            let mut available = 0u32;
            if unsafe {
                PeekNamedPipe(
                    pipe.as_raw_handle().cast(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if available == 0 {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            // Read only bytes already present in the pipe. Waiting for the
            // entire frame would deadlock if the parent writes more than the
            // finite Windows anonymous-pipe buffer can hold.
            let count = (available as usize).min(output.len()).min(4096);
            let read = pipe.read(&mut output[..count])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "broker reply pipe closed",
                ));
            }
            output = &mut output[read..];
        }
        Ok(())
    }

    fn broker_read_frame(pipe: &mut File, timeout: Duration) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut size = [0u8; 4];
        broker_read_exact_bounded(pipe, &mut size, deadline)?;
        let size = u32::from_le_bytes(size) as usize;
        if size == 0 || size > BROKER_FRAME_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "broker response frame exceeds cap",
            ));
        }
        let mut bytes = vec![0; size];
        broker_read_exact_bounded(pipe, &mut bytes, deadline)?;
        Ok(bytes)
    }

    fn broker_control_available(pipe: &File) -> io::Result<bool> {
        let mut available = 0u32;
        if unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle().cast(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(available >= 4)
    }

    fn public_dom_denial(reason: &'static str) -> &'static str {
        // No arbitrary error description, page content or URL crosses the
        // sealed pipe. These values form a closed native protocol vocabulary.
        match reason {
            "observation-page-stale" => "page-stale",
            "observation-source-denied"
            | "observation-source-invalid"
            | "observation-source-mismatch" => "source-mismatch",
            "observation-result-bounds"
            | "observation-element-bounds"
            | "observation-result-oversize"
            | "observation-identity-bounds"
            | "observation-request-bounds" => "bounds-exceeded",
            "observation-native-source-unavailable"
            | "observation-native-controller-unavailable"
            | "observation-native-window-unavailable" => "dom-unavailable",
            "observation-version-denied" => "version-denied",
            "observation-result-invalid"
            | "observation-role-denied"
            | "observation-heading-invalid"
            | "observation-ui-dispatch"
            | "observation-script-failed"
            | "observation-identity-invalid"
            | "observation-identity-unavailable"
            | "observation-identity-probe-invalid"
            | "observation-baseline-race-verified"
            | "observation-timeout"
            | "observation-session-broken" => "observation-failed",
            _ => "unknown",
        }
    }

    type NativeDomCdpDone = Box<dyn FnOnce(Result<String, &'static str>)>;

    fn native_dom_cdp_on_ui(
        core: &ICoreWebView2,
        method: &'static str,
        parameters: String,
        done: NativeDomCdpDone,
    ) {
        native_dom_cdp_with_limit_on_ui(core, method, parameters, PRODUCTION_DOM_FRAME_LIMIT, done);
    }

    fn native_dom_cdp_with_limit_on_ui(
        core: &ICoreWebView2,
        method: &'static str,
        parameters: String,
        max_output: usize,
        done: NativeDomCdpDone,
    ) {
        // The callback remains on WebView2's UI COM apartment. No CDP
        // debugging endpoint, remote debugger or external process exists.
        let pending = Rc::new(RefCell::new(Some(done)));
        let completed_pending = pending.clone();
        let completion =
            CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |hr, output| {
                let checked = if hr.is_err() || output.len() > max_output {
                    Err("observation-identity-unavailable")
                } else {
                    Ok(output.to_string())
                };
                let done = completed_pending.borrow_mut().take();
                if let Some(done) = done {
                    done(checked);
                }
                Ok(())
            }));
        if unsafe {
            core.CallDevToolsProtocolMethod(
                &HSTRING::from(method),
                &HSTRING::from(parameters),
                &completion,
            )
        }
        .is_err()
        {
            let done = pending.borrow_mut().take();
            if let Some(done) = done {
                done(Err("observation-identity-unavailable"));
            }
        }
    }

    fn screenshot_chunk_crc(bytes: &[u8]) -> u32 {
        let mut crc: u32 = !0;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 };
            }
        }
        !crc
    }

    fn screenshot_png_bounds(data: &[u8]) -> Result<(u32, u32), &'static str> {
        if data.len() < 57
            || data.len() > PRODUCTION_SCREENSHOT_BYTES_LIMIT
            || !data.starts_with(b"\x89PNG\r\n\x1a\n")
            || &data[12..16] != b"IHDR"
            || u32::from_be_bytes(data[8..12].try_into().unwrap()) != 13
        {
            return Err("native-screenshot-invalid-png");
        }
        let width = u32::from_be_bytes(data[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(data[20..24].try_into().unwrap());
        if width == 0 || width > 1024 || height == 0 || height > 768
            || data[24] != 8 // enforce 8-bit pixels, not unusual high-depth images
            || !matches!(data[25], 2 | 6)
            || data[26..29] != [0, 0, 0]
        // RGB/RGBA only
        {
            return Err("native-screenshot-viewport-or-format-denied");
        }
        let mut position = 8usize;
        let mut chunks = 0usize;
        let mut idat_seen = false;
        let mut end_seen = false;
        while position < data.len() {
            if data.len() - position < 12 || chunks >= 128 {
                return Err("native-screenshot-png-chunks-invalid");
            }
            let len = u32::from_be_bytes(data[position..position + 4].try_into().unwrap()) as usize;
            let end = position
                .checked_add(len + 12)
                .filter(|v| *v <= data.len())
                .ok_or("native-screenshot-png-chunks-oversize")?;
            let tag = &data[position + 4..position + 8];
            if (chunks == 0 && tag != b"IHDR")
                || (tag != b"IHDR" && tag != b"IDAT" && tag != b"IEND")
                || (tag == b"IHDR" && (chunks != 0 || len != 13))
                || (tag == b"IDAT" && len == 0)
                || (tag == b"IEND" && (len != 0 || !idat_seen || end != data.len()))
            {
                return Err("native-screenshot-png-chunk-denied");
            }
            if screenshot_chunk_crc(&data[position + 4..end - 4])
                != u32::from_be_bytes(data[end - 4..end].try_into().unwrap())
            {
                return Err("native-screenshot-png-chunk-crc-mismatch");
            }
            idat_seen |= tag == b"IDAT";
            end_seen |= tag == b"IEND";
            position = end;
            chunks += 1;
        }
        if !idat_seen || !end_seen {
            return Err("native-screenshot-png-incomplete");
        }
        Ok((width, height))
    }

    fn parse_native_screenshot_cdp(raw: &str) -> Result<(String, String, u32, u32), &'static str> {
        if raw.is_empty() || raw.len() > PRODUCTION_SCREENSHOT_CDP_LIMIT {
            return Err("native-screenshot-cdp-bounds");
        }
        let document: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "native-screenshot-cdp-invalid")?;
        let fields = document
            .as_object()
            .ok_or("native-screenshot-cdp-invalid")?;
        if fields.len() != 1 {
            return Err("native-screenshot-cdp-untrusted-fields");
        }
        let encoded = fields
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or("native-screenshot-cdp-data-missing")?;
        if encoded.len() > 90 * 1024 || encoded.is_empty() {
            return Err("native-screenshot-cdp-oversize");
        }
        let png = BASE64
            .decode(encoded.as_bytes())
            .map_err(|_| "native-screenshot-base64-invalid")?;
        let (width, height) = screenshot_png_bounds(&png)?;
        Ok((
            encoded.to_owned(),
            format!("{:x}", Sha256::digest(&png)),
            width,
            height,
        ))
    }

    fn capture_native_screenshot_on_ui(
        app: &tauri::AppHandle,
        expected_url: &str,
        generation: u64,
        current_generation: Arc<AtomicU64>,
        stats: Arc<BrokerStats>,
    ) -> Result<(String, String, u32, u32), &'static str> {
        if stats.broken.load(Ordering::Acquire)
            || stats.pending.load(Ordering::Acquire) != 0
            || current_generation.load(Ordering::Acquire) != generation
        {
            return Err("native-screenshot-page-stale");
        }
        let (tx, rx) = mpsc::sync_channel::<Result<_, &'static str>>(1);
        let window_app = app.clone();
        let original_source = expected_url.to_owned();
        app.run_on_main_thread(move || {
            let tx_ui = tx.clone();
            let dispatched = window_app
                .get_webview_window("browser-host")
                .ok_or("native-screenshot-window-unavailable")
                .and_then(|window| {
                    window
                        .with_webview(move |native| {
                            let sender = tx_ui.clone();
                            let core = match unsafe { native.controller().CoreWebView2() } {
                                Ok(core) => core,
                                Err(_) => {
                                    let _ = sender
                                        .send(Err("native-screenshot-controller-unavailable"));
                                    return;
                                }
                            };
                            let mut source = PWSTR::null();
                            if unsafe { core.Source(&mut source) }.is_err()
                                || take_pwstr(source) != original_source
                                || current_generation.load(Ordering::Acquire) != generation
                                || stats.pending.load(Ordering::Acquire) != 0
                                || stats.broken.load(Ordering::Acquire)
                            {
                                let _ = sender.send(Err("native-screenshot-source-changed"));
                                return;
                            }
                            native_dom_cdp_with_limit_on_ui(
                                &core,
                                "Page.captureScreenshot",
                                json!({
                                    "format": "png",
                                    "fromSurface": true,
                                    "captureBeyondViewport": false,
                                    "optimizeForSpeed": true
                                })
                                .to_string(),
                                PRODUCTION_SCREENSHOT_CDP_LIMIT,
                                Box::new(move |output| {
                                    let checked =
                                        output.and_then(|raw| parse_native_screenshot_cdp(&raw));
                                    let _ = sender.send(checked);
                                }),
                            );
                        })
                        .map_err(|_| "native-screenshot-ui-unavailable")
                });
            if dispatched.is_err() {
                let _ = tx.send(Err("native-screenshot-ui-unavailable"));
            }
        })
        .map_err(|_| "native-screenshot-ui-unavailable")?;
        rx.recv_timeout(PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "native-screenshot-timeout")?
    }

    fn observe_dom_on_ui(
        app: &tauri::AppHandle,
        expected_url: &str,
        request_generation: u64,
        current_generation: Arc<AtomicU64>,
        stats: Arc<BrokerStats>,
        baseline_probe: bool,
    ) -> Result<NativeDomObservation, &'static str> {
        if stats.broken.load(Ordering::Acquire)
            || stats.pending.load(Ordering::Acquire) != 0
            || current_generation.load(Ordering::Acquire) != request_generation
        {
            return Err("observation-page-stale");
        }
        // All COM use, including the post-CDP source recheck, happens on
        // WebView2's original UI apartment.
        let expected = expected_url.to_owned();
        let identity_script = production_dom_identity_js_with_baseline_probe(baseline_probe)?;
        let (tx, rx) = mpsc::sync_channel::<Result<NativeDomObservation, &'static str>>(1);
        let app_for_ui = app.clone();
        app.run_on_main_thread(move || {
            let tx_ui = tx.clone();
            let dispatched = app_for_ui
                .get_webview_window("browser-host")
                .ok_or("observation-native-window-unavailable")
                .and_then(|window| {
                    window
                        .with_webview(move |native| {
                            let sender = tx_ui.clone();
                            let core = match unsafe { native.controller().CoreWebView2() } {
                                Ok(core) => core,
                                Err(_) => {
                                    let _ = sender
                                        .send(Err("observation-native-controller-unavailable"));
                                    return;
                                }
                            };
                            let mut raw_source = PWSTR::null();
                            if unsafe { core.Source(&mut raw_source) }.is_err() {
                                let _ = sender.send(Err("observation-native-source-unavailable"));
                                return;
                            }
                            if take_pwstr(raw_source) != expected
                                || current_generation.load(Ordering::Acquire) != request_generation
                                || stats.broken.load(Ordering::Acquire)
                                || stats.pending.load(Ordering::Acquire) != 0
                            {
                                let _ = sender.send(Err("observation-page-stale"));
                                return;
                            }
                            let callback_core = core.clone();
                            let callback_generation = current_generation.clone();
                            let callback_stats = stats.clone();
                            let callback_expected = expected.clone();
                            let capture = json!({
                                "expression": identity_script,
                                "objectGroup": "clack-native-dom-observation",
                                "returnByValue": false,
                                "silent": true,
                                "awaitPromise": false,
                                "generatePreview": false
                            })
                            .to_string();
                            native_dom_cdp_on_ui(
                                &core,
                                "Runtime.evaluate",
                                capture,
                                Box::new(move |root_result| {
                                    let root_object_id = match root_result
                                        .and_then(|raw| parse_dom_identity_root(&raw))
                                    {
                                        Ok(root) => root,
                                        Err(reason) => {
                                            let _ = sender.send(Err(reason));
                                            return;
                                        }
                                    };
                                    // The native MutationObserver was armed
                                    // before the walker visited its first node.
                                    // Read both the closed snapshot and the
                                    // retained node count from that SAME walk.
                                    // The callback refuses any queued mutation.
                                    #[cfg(debug_assertions)]
                                    let read_declaration = if baseline_probe {
                                        DOM_BASELINE_RACE_READ_JS
                                    } else {
                                        DOM_CAPTURE_READ_JS
                                    };
                                    #[cfg(not(debug_assertions))]
                                    let read_declaration = DOM_CAPTURE_READ_JS;
                                    let parameters = json!({
                                        "objectId": root_object_id,
                                        "functionDeclaration": read_declaration,
                                        "returnByValue": true,
                                        "silent": true,
                                        "awaitPromise": false,
                                        "generatePreview": false
                                    })
                                    .to_string();
                                    let result_sender = sender.clone();
                                    let validation_core = callback_core.clone();
                                    native_dom_cdp_on_ui(
                                        &callback_core,
                                        "Runtime.callFunctionOn",
                                        parameters,
                                        Box::new(move |snapshot_result| {
                                            let checked = (|| {
                                                let mut actual_source = PWSTR::null();
                                                if unsafe {
                                                    validation_core.Source(&mut actual_source)
                                                }
                                                .is_err()
                                                {
                                                    return Err(
                                                        "observation-native-source-unavailable",
                                                    );
                                                }
                                                if take_pwstr(actual_source) != callback_expected
                                                    || callback_generation.load(Ordering::Acquire)
                                                        != request_generation
                                                    || callback_stats.broken.load(Ordering::Acquire)
                                                    || callback_stats
                                                        .pending
                                                        .load(Ordering::Acquire)
                                                        != 0
                                                {
                                                    return Err("observation-page-stale");
                                                }
                                                let raw = snapshot_result?;
                                                #[cfg(debug_assertions)]
                                                if baseline_probe {
                                                    let parsed: serde_json::Value = serde_json::from_str(&raw)
                                                        .map_err(|_| "observation-identity-invalid")?;
                                                    let value = parsed.pointer("/result/value")
                                                        .ok_or("observation-identity-invalid")?;
                                                    if ["observed", "firstDenied", "secondDenied"]
                                                        .iter().all(|key| value.get(*key).and_then(|v| v.as_bool()) == Some(true))
                                                    {
                                                        return Err("observation-baseline-race-verified");
                                                    }
                                                    return Err("observation-identity-invalid");
                                                }
                                                let snapshot = parse_dom_identity_snapshot(&raw)?;
                                                Ok(NativeDomObservation {
                                                    snapshot,
                                                    root_object_id,
                                                })
                                            })(
                                            );
                                            let _ = result_sender.send(checked);
                                        }),
                                    );
                                }),
                            );
                        })
                        .map_err(|_| "observation-ui-dispatch")
                });
            if dispatched.is_err() {
                let _ = tx.send(Err("observation-ui-dispatch"));
            }
        })
        .map_err(|_| "observation-ui-dispatch")?;
        rx.recv_timeout(PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "observation-timeout")?
    }

    struct DomRecheckMode {
        debug_replace_heading: bool,
        debug_mutation_kind: Option<String>,
        activate_exact_click: bool,
        activate_popup_click: bool,
        approved_link_destination: Option<String>,
    }

    fn recheck_dom_on_ui(
        app: &tauri::AppHandle,
        expected_url: &str,
        request_generation: u64,
        reference: NativeDomNodeRef,
        current_generation: Arc<AtomicU64>,
        stats: Arc<BrokerStats>,
        mode: DomRecheckMode,
    ) -> Result<DomActionResult, &'static str> {
        let DomRecheckMode {
            debug_replace_heading,
            debug_mutation_kind,
            activate_exact_click,
            activate_popup_click,
            approved_link_destination,
        } = mode;
        if (debug_replace_heading && (activate_exact_click || activate_popup_click
            || debug_mutation_kind.is_some()))
            || (activate_exact_click && activate_popup_click)
            || (debug_mutation_kind.is_some() && (activate_exact_click || activate_popup_click))
        {
            return Err("action-mode-conflict");
        }
        if (activate_exact_click && approved_link_destination.as_ref().is_none_or(|url|
                url.is_empty() || url.len() > 2048))
            || (!activate_exact_click && approved_link_destination.is_some())
        {
            return Err("action-original-destination-approval-missing");
        }
        #[cfg(not(debug_assertions))]
        if debug_replace_heading {
            return Err("debug-dom-replacement-unavailable");
        }
        #[cfg(not(debug_assertions))]
        if debug_mutation_kind.is_some() {
            return Err("debug-dom-link-mutation-unavailable");
        }
        if stats.broken.load(Ordering::Acquire)
            || stats.pending.load(Ordering::Acquire) != 0
            || current_generation.load(Ordering::Acquire) != request_generation
            || reference.page_generation != request_generation
        {
            return Err("recheck-page-stale");
        }
        let expected = expected_url.to_owned();
        let (tx, rx) = mpsc::sync_channel::<Result<DomActionResult, &'static str>>(1);
        let app_for_ui = app.clone();
        app.run_on_main_thread(move || {
            let tx_ui = tx.clone();
            let dispatched = app_for_ui
                .get_webview_window("browser-host")
                .ok_or("recheck-native-window-unavailable")
                .and_then(|window| {
                    window
                        .with_webview(move |native| {
                            let sender = tx_ui.clone();
                            let core = match unsafe { native.controller().CoreWebView2() } {
                                Ok(core) => core,
                                Err(_) => {
                                    let _ =
                                        sender.send(Err("recheck-native-controller-unavailable"));
                                    return;
                                }
                            };
                            let mut source = PWSTR::null();
                            if unsafe { core.Source(&mut source) }.is_err() {
                                let _ = sender.send(Err("recheck-native-source-unavailable"));
                                return;
                            }
                            if take_pwstr(source) != expected
                                || current_generation.load(Ordering::Acquire) != request_generation
                                || stats.broken.load(Ordering::Acquire)
                                || stats.pending.load(Ordering::Acquire) != 0
                            {
                                let _ = sender.send(Err("recheck-page-stale"));
                                return;
                            }
                            let callback_core = core.clone();
                            let callback_generation = current_generation.clone();
                            let callback_stats = stats.clone();
                            let callback_expected = expected.clone();
                            let mutating_link = debug_mutation_kind.is_some();
                            let declaration = if activate_popup_click {
                                DOM_EXACT_POPUP_CLICK_JS
                            } else if activate_exact_click {
                                DOM_EXACT_CLICK_JS
                            } else if mutating_link {
                                #[cfg(debug_assertions)]
                                {
                                    DOM_DEBUG_MUTATE_LINK_JS
                                }
                                #[cfg(not(debug_assertions))]
                                {
                                    DOM_NODE_RECHECK_JS
                                }
                            } else if debug_replace_heading {
                                #[cfg(debug_assertions)]
                                {
                                    DOM_DEBUG_REPLACE_HEADING_JS
                                }
                                #[cfg(not(debug_assertions))]
                                {
                                    DOM_NODE_RECHECK_JS
                                }
                            } else {
                                DOM_NODE_RECHECK_JS
                            };
                            let parameters = json!({
                                "objectId": reference.root_object_id,
                                "functionDeclaration": declaration,
                                "arguments": [
                                    { "value": reference.slot },
                                    { "value": debug_mutation_kind.or(approved_link_destination) }
                                ],
                                "returnByValue": activate_exact_click || activate_popup_click,
                                "silent": true,
                                "awaitPromise": false,
                                "generatePreview": false
                            })
                            .to_string();
                            native_dom_cdp_on_ui(
                                &core,
                                "Runtime.callFunctionOn",
                                parameters,
                                Box::new(move |remote| {
                                    let checked = (|| {
                                        // For an effectful activation the DOM
                                        // may have navigated before this COM
                                        // callback. Never misclassify the
                                        // resulting source change as a stale
                                        // *pre*-dispatch reference. Failure
                                        // to get a closed ACK is UNKNOWN.
                                        if activate_exact_click || activate_popup_click {
                                            let raw = remote?;
                                            return if activate_popup_click {
                                                parse_dom_popup_activation_response(
                                                    &raw,
                                                    &callback_expected,
                                                )
                                            } else {
                                                parse_dom_activation_response(
                                                    &raw,
                                                    &callback_expected,
                                                )
                                            };
                                        }
                                        let mut source = PWSTR::null();
                                        if unsafe { callback_core.Source(&mut source) }.is_err() {
                                            return Err("recheck-native-source-unavailable");
                                        }
                                        if take_pwstr(source) != callback_expected
                                            || callback_generation.load(Ordering::Acquire)
                                                != request_generation
                                            || callback_stats.broken.load(Ordering::Acquire)
                                            || callback_stats.pending.load(Ordering::Acquire) != 0
                                        {
                                            return Err("recheck-page-stale");
                                        }
                                        let raw = remote?;
                                        if debug_replace_heading || mutating_link {
                                            #[cfg(debug_assertions)]
                                            {
                                                return Ok((
                                                    parse_dom_debug_replacement_response(&raw),
                                                    None,
                                                    None,
                                                ));
                                            }
                                            #[cfg(not(debug_assertions))]
                                            {
                                                return Err("debug-dom-replacement-unavailable");
                                            }
                                        }
                                        Ok((parse_dom_node_recheck_response(&raw), None, None))
                                    })();
                                    let _ = sender.send(checked);
                                }),
                            );
                        })
                        .map_err(|_| "recheck-ui-dispatch")
                });
            if dispatched.is_err() {
                let _ = tx.send(Err("recheck-ui-dispatch"));
            }
        })
        .map_err(|_| "recheck-ui-dispatch")?;
        rx.recv_timeout(PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "recheck-timeout")?
    }

    struct ExactControlAction {
        action: String,
        text: Option<String>,
        option_slot: Option<usize>,
        delta_y: Option<i32>,
    }

    fn exact_control_action_on_ui(
        app: &tauri::AppHandle,
        expected_url: &str,
        request_generation: u64,
        reference: NativeDomNodeRef,
        control: ExactControlAction,
        current_generation: Arc<AtomicU64>,
        stats: Arc<BrokerStats>,
    ) -> Result<bool, &'static str> {
        let ExactControlAction {
            action,
            text,
            option_slot,
            delta_y,
        } = control;
        if stats.broken.load(Ordering::Acquire)
            || stats.pending.load(Ordering::Acquire) != 0
            || current_generation.load(Ordering::Acquire) != request_generation
            || reference.page_generation != request_generation
        {
            return Err("action-page-stale");
        }
        let expected = expected_url.to_owned();
        let (tx, rx) = mpsc::sync_channel::<Result<bool, &'static str>>(1);
        let app_for_ui = app.clone();
        app.run_on_main_thread(move || {
            let tx_ui = tx.clone();
            let dispatched = app_for_ui
                .get_webview_window("browser-host")
                .ok_or("action-native-window-unavailable")
                .and_then(|window| {
                    window
                        .with_webview(move |native| {
                            let sender = tx_ui.clone();
                            let core = match unsafe { native.controller().CoreWebView2() } {
                                Ok(core) => core,
                                Err(_) => {
                                    let _ =
                                        sender.send(Err("action-native-controller-unavailable"));
                                    return;
                                }
                            };
                            let mut source = PWSTR::null();
                            if unsafe { core.Source(&mut source) }.is_err() {
                                let _ = sender.send(Err("action-native-source-unavailable"));
                                return;
                            }
                            if take_pwstr(source) != expected
                                || current_generation.load(Ordering::Acquire) != request_generation
                                || stats.broken.load(Ordering::Acquire)
                                || stats.pending.load(Ordering::Acquire) != 0
                            {
                                let _ = sender.send(Err("action-page-stale"));
                                return;
                            }
                            let readback_core = core.clone();
                            let readback_source = expected.clone();
                            let readback_generation = current_generation.clone();
                            let readback_stats = stats.clone();
                            let readback_ref = reference.clone();
                            let readback_action = action.clone();
                            let readback_text = text.clone();
                            let declaration = if action == "submit" {
                                DOM_EXACT_SUBMIT_JS
                            } else {
                                DOM_EXACT_CONTROL_ACTION_JS
                            };
                            let parameters = json!({
                                "objectId": reference.root_object_id,
                                "functionDeclaration": declaration,
                                "arguments": [
                                    {"value": reference.slot},
                                    {"value": action},
                                    {"value": text},
                                    {"value": option_slot},
                                    {"value": delta_y}
                                ],
                                "returnByValue": true,
                                "silent": true,
                                "awaitPromise": false,
                                "generatePreview": false
                            })
                            .to_string();
                            native_dom_cdp_on_ui(
                                &core,
                                "Runtime.callFunctionOn",
                                parameters,
                                Box::new(move |remote| {
                                    // The FIRST renderer result only says a local
                                    // mutation was attempted. It cannot confirm
                                    // a resulting state or remote business effect.
                                    match remote.and_then(|raw| parse_dom_control_action_response(&raw)) {
                                        Ok(false) => {
                                            let _ = sender.send(Ok(false));
                                        }
                                        Err(reason) => {
                                            let _ = sender.send(Err(reason));
                                        }
                                        Ok(true) => {
                                            let mut source = PWSTR::null();
                                            if unsafe { readback_core.Source(&mut source) }.is_err()
                                                || take_pwstr(source) != readback_source
                                                || readback_generation.load(Ordering::Acquire) != request_generation
                                                || readback_stats.broken.load(Ordering::Acquire)
                                                || readback_stats.pending.load(Ordering::Acquire) != 0
                                            {
                                                let _ = sender.send(Err("action-second-com-page-changed"));
                                                return;
                                            }
                                            let recheck = json!({
                                                "objectId": readback_ref.root_object_id,
                                                "functionDeclaration": DOM_EXACT_CONTROL_POSTCONDITION_JS,
                                                "arguments": [
                                                    {"value":readback_ref.slot},
                                                    {"value":readback_action},
                                                    {"value":readback_text},
                                                    {"value":option_slot},
                                                    {"value":delta_y}
                                                ],
                                                "returnByValue": true,
                                                "silent": true,
                                                "awaitPromise": false,
                                                "generatePreview": false
                                            }).to_string();
                                            native_dom_cdp_on_ui(
                                                &readback_core, "Runtime.callFunctionOn", recheck,
                                                Box::new(move |second| {
                                                    // This second authenticated COM callback
                                                    // independently reads the original Node.
                                                    // Even success is local only; the parent
                                                    // continues to classify external effects
                                                    // UNKNOWN and forbids automatic replay.
                                                    let result = second.and_then(|raw|
                                                        parse_dom_control_postcondition_response(&raw));
                                                    let _ = sender.send(result);
                                                }),
                                            );
                                        }
                                    }
                                }),
                            );
                        })
                        .map_err(|_| "action-ui-dispatch")
                });
            if dispatched.is_err() {
                let _ = tx.send(Err("action-ui-dispatch"));
            }
        })
        .map_err(|_| "action-ui-dispatch")?;
        rx.recv_timeout(PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "action-timeout")?
    }

    fn capture_retained_link_on_ui(
        app: &tauri::AppHandle,
        expected_url: &str,
        generation: u64,
        link: NativeDomNodeRef,
        current_generation: Arc<AtomicU64>,
        stats: Arc<BrokerStats>,
    ) -> Result<Option<String>, &'static str> {
        if stats.broken.load(Ordering::Acquire)
            || stats.pending.load(Ordering::Acquire) != 0
            || current_generation.load(Ordering::Acquire) != generation
            || link.page_generation != generation
        {
            return Err("link-capture-page-stale");
        }
        let expected = expected_url.to_owned();
        let (tx, rx) = mpsc::sync_channel::<Result<Option<String>, &'static str>>(1);
        let app_for_ui = app.clone();
        app.run_on_main_thread(move || {
            let tx_ui = tx.clone();
            let dispatched = app_for_ui
                .get_webview_window("browser-host")
                .ok_or("link-capture-window-unavailable")
                .and_then(|window| {
                    window
                        .with_webview(move |native| {
                            let sender = tx_ui.clone();
                            let core = match unsafe { native.controller().CoreWebView2() } {
                                Ok(core) => core,
                                Err(_) => {
                                    let _ = sender.send(Err("link-capture-controller-unavailable"));
                                    return;
                                }
                            };
                            let mut source = PWSTR::null();
                            if unsafe { core.Source(&mut source) }.is_err()
                                || take_pwstr(source) != expected
                                || current_generation.load(Ordering::Acquire) != generation
                                || stats.broken.load(Ordering::Acquire)
                                || stats.pending.load(Ordering::Acquire) != 0
                            {
                                let _ = sender.send(Err("link-capture-native-page-changed"));
                                return;
                            }
                            let parameters = json!({
                                "objectId":link.root_object_id,
                                "functionDeclaration":DOM_EXACT_LINK_CAPTURE_JS,
                                "arguments":[{"value":link.slot}],
                                "returnByValue":true,
                                "silent":true,
                                "awaitPromise":false,
                                "generatePreview":false
                            }).to_string();
                            native_dom_cdp_on_ui(
                                &core,
                                "Runtime.callFunctionOn",
                                parameters,
                                Box::new(move |remote| {
                                    let result = remote.and_then(|raw|
                                        parse_dom_link_capture_response(&raw));
                                    let _ = sender.send(result);
                                }),
                            );
                        })
                        .map_err(|_| "link-capture-ui-dispatch")
                });
            if dispatched.is_err() {
                let _ = tx.send(Err("link-capture-ui-dispatch"));
            }
        })
        .map_err(|_| "link-capture-ui-dispatch")?;
        rx.recv_timeout(PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "link-capture-timeout")?
    }

    fn capture_retained_form_on_ui(
        app: &tauri::AppHandle,
        expected_url: &str,
        generation: u64,
        submitter: NativeDomNodeRef,
        form_slot: usize,
        current_generation: Arc<AtomicU64>,
        stats: Arc<BrokerStats>,
    ) -> Result<Option<(String, String)>, &'static str> {
        if stats.broken.load(Ordering::Acquire)
            || stats.pending.load(Ordering::Acquire) != 0
            || current_generation.load(Ordering::Acquire) != generation
            || submitter.page_generation != generation
        {
            return Err("form-capture-page-stale");
        }
        let expected = expected_url.to_owned();
        let (tx, rx) = mpsc::sync_channel::<Result<Option<(String, String)>, &'static str>>(1);
        let app_for_ui = app.clone();
        app.run_on_main_thread(move || {
            let tx_ui = tx.clone();
            let dispatched = app_for_ui
                .get_webview_window("browser-host")
                .ok_or("form-capture-window-unavailable")
                .and_then(|window| {
                    window
                        .with_webview(move |native| {
                            let sender = tx_ui.clone();
                            let core = match unsafe { native.controller().CoreWebView2() } {
                                Ok(core) => core,
                                Err(_) => {
                                    let _ = sender.send(Err("form-capture-controller-unavailable"));
                                    return;
                                }
                            };
                            let mut source = PWSTR::null();
                            if unsafe { core.Source(&mut source) }.is_err()
                                || take_pwstr(source) != expected
                                || current_generation.load(Ordering::Acquire) != generation
                                || stats.broken.load(Ordering::Acquire)
                                || stats.pending.load(Ordering::Acquire) != 0
                            {
                                let _ = sender.send(Err("form-capture-native-page-changed"));
                                return;
                            }
                            let parameters = json!({
                                "objectId": submitter.root_object_id,
                                "functionDeclaration": DOM_EXACT_FORM_CAPTURE_JS,
                                "arguments": [
                                    {"value":submitter.slot},
                                    {"value":form_slot}
                                ],
                                "returnByValue": true,
                                "silent": true,
                                "awaitPromise": false,
                                "generatePreview": false
                            })
                            .to_string();
                            native_dom_cdp_on_ui(
                                &core,
                                "Runtime.callFunctionOn",
                                parameters,
                                Box::new(move |remote| {
                                    let result = remote
                                        .and_then(|raw| parse_dom_form_capture_response(&raw));
                                    let _ = sender.send(result);
                                }),
                            );
                        })
                        .map_err(|_| "form-capture-ui-dispatch")
                });
            if dispatched.is_err() {
                let _ = tx.send(Err("form-capture-ui-dispatch"));
            }
        })
        .map_err(|_| "form-capture-ui-dispatch")?;
        rx.recv_timeout(PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "form-capture-timeout")?
    }

    // Native owner context shared by one sealed control turn. None of these
    // fields are supplied by the child frame being validated.
    struct DomControlScope<'a> {
        app: &'a tauri::AppHandle,
        session: &'a str,
        popup_slot: &'a Mutex<PopupExpectation>,
        network_admission: &'a ProductionNetworkAdmission,
        page_generation: Arc<AtomicU64>,
        stats: Arc<BrokerStats>,
        initial_url: &'a str,
    }

    fn service_parent_link_capture_frame(
        frame: &[u8],
        write: &mut File,
        scope: DomControlScope<'_>,
        latest_observation_id: u64,
        last_check_sequence: &mut u64,
        identities: &NativeDomIdentity,
    ) -> Result<(), &'static str> {
        let DomControlScope {
            app, session, page_generation, stats, initial_url, ..
        } = scope;
        let request: ParentDomLinkCaptureRequest =
            serde_json::from_slice(frame).map_err(|_| "link-capture-request-invalid")?;
        let check = json!({
            "version":request.version,"kind":"recheck-element",
            "session":request.session,"checkSequence":request.check_sequence,
            "observationId":request.observation_id,"pageGeneration":request.page_generation,
            "sourceId":request.source_id,"index":request.index,"ordinal":request.ordinal
        }).to_string();
        let (_, retained) = validate_dom_recheck_request(
            check.as_bytes(), session, *last_check_sequence, latest_observation_id,
            page_generation.load(Ordering::Acquire), initial_url, identities,
        )?;
        if request.kind != "capture-link" {
            return Err("link-capture-kind-denied");
        }
        // Even an obsolete/denied original node burns its check sequence.
        *last_check_sequence = request.check_sequence;
        let captured = retained
            .filter(|node| identities.may_click(node))
            .and_then(|node| capture_retained_link_on_ui(
                app, initial_url, request.page_generation, node,
                page_generation.clone(), stats.clone(),
            ).ok().flatten());
        let valid = captured.is_some()
            && page_generation.load(Ordering::Acquire) == request.page_generation
            && !stats.broken.load(Ordering::Acquire)
            && stats.pending.load(Ordering::Acquire) == 0;
        let reply = ChildDomLinkCaptureReply {
            version: 2,
            kind: "link-capture",
            session: &request.session,
            check_sequence: request.check_sequence,
            observation_id: request.observation_id,
            page_generation: request.page_generation,
            source_id: &request.source_id,
            index: request.index,
            ordinal: request.ordinal,
            state: if valid { "CAPTURED" } else { "STALE" },
            destination: if valid { captured } else { None },
        };
        let bytes = serde_json::to_vec(&reply).map_err(|_| "link-capture-reply-invalid")?;
        if bytes.is_empty() || bytes.len() > 4096 {
            return Err("link-capture-reply-bounds");
        }
        broker_write_frame(write, &bytes).map_err(|_| "link-capture-reply-pipe")
    }

    fn service_parent_form_capture_frame(
        frame: &[u8],
        write: &mut File,
        scope: DomControlScope<'_>,
        latest_observation_id: u64,
        last_check_sequence: &mut u64,
        identities: &NativeDomIdentity,
    ) -> Result<(), &'static str> {
        let DomControlScope {
            app,
            session,
            page_generation,
            stats,
            initial_url,
            ..
        } = scope;
        let request: ParentDomFormCaptureRequest =
            serde_json::from_slice(frame).map_err(|_| "form-capture-request-invalid")?;
        let check = json!({
            "version":request.version, "kind":"recheck-element",
            "session":request.session, "checkSequence":request.check_sequence,
            "observationId":request.observation_id, "pageGeneration":request.page_generation,
            "sourceId":request.source_id, "index":request.index, "ordinal":request.ordinal
        })
        .to_string();
        let (_, submitter) = validate_dom_recheck_request(
            check.as_bytes(),
            session,
            *last_check_sequence,
            latest_observation_id,
            page_generation.load(Ordering::Acquire),
            initial_url,
            identities,
        )?;
        if request.kind != "capture-form"
            || request.form_index == request.index
            || request.form_ordinal >= PRODUCTION_DOM_MAX_ELEMENTS as u32
        {
            return Err("form-capture-original-form-required");
        }
        *last_check_sequence = request.check_sequence;
        let form = identities
            .reference_at(request.form_index, request.form_ordinal)
            .ok();
        let captured = match (submitter, form) {
            (Some(submitter), Some(form)) if identities.may_submit(&submitter, &form) => {
                capture_retained_form_on_ui(
                    app,
                    initial_url,
                    request.page_generation,
                    submitter,
                    form.slot,
                    page_generation.clone(),
                    stats.clone(),
                )
                .ok()
                .flatten()
            }
            _ => None,
        };
        let valid = captured.is_some()
            && page_generation.load(Ordering::Acquire) == request.page_generation
            && !stats.broken.load(Ordering::Acquire)
            && stats.pending.load(Ordering::Acquire) == 0;
        // Only the parent/host *sealed pipe* ever carries these potentially
        // sensitive original control values; no page or model receives them.
        let reply = ChildDomFormCaptureReply {
            version: 2,
            kind: "form-capture",
            session: &request.session,
            check_sequence: request.check_sequence,
            observation_id: request.observation_id,
            page_generation: request.page_generation,
            source_id: &request.source_id,
            index: request.index,
            ordinal: request.ordinal,
            form_index: request.form_index,
            form_ordinal: request.form_ordinal,
            state: if valid { "CAPTURED" } else { "STALE" },
            method: valid.then_some("POST"),
            encoding: valid.then_some("application/x-www-form-urlencoded"),
            destination: if valid {
                captured.as_ref().map(|v| v.0.clone())
            } else {
                None
            },
            body: if valid { captured.map(|v| v.1) } else { None },
        };
        let bytes = serde_json::to_vec(&reply).map_err(|_| "form-capture-reply-invalid")?;
        if bytes.is_empty() || bytes.len() > 8192 {
            return Err("form-capture-reply-bounds");
        }
        broker_write_frame(write, &bytes).map_err(|_| "form-capture-reply-pipe")
    }

    fn service_parent_screenshot_frame(
        frame: &[u8],
        write: &mut File,
        scope: DomControlScope<'_>,
        latest_observation_id: u64,
        last_check_sequence: &mut u64,
        identities: &NativeDomIdentity,
    ) -> Result<(), &'static str> {
        let DomControlScope {
            app,
            session,
            page_generation,
            stats,
            initial_url,
            ..
        } = scope;
        let request: ParentDomScreenshotRequest =
            serde_json::from_slice(frame).map_err(|_| "screenshot-request-invalid")?;
        if request.version != 2
            || request.kind != "capture-screenshot"
            || request.session != session
            || request.check_sequence == 0
            || request.check_sequence > PRODUCTION_DOM_MAX_CHECKS
            || request.check_sequence != last_check_sequence.saturating_add(1)
            || request.observation_id == 0
            || request.observation_id != latest_observation_id
            || request.observation_id != identities.observation_id
            || request.page_generation != page_generation.load(Ordering::Acquire)
            || request.page_generation != identities.page_generation
            || request.source_id != production_dom_source_id(initial_url)?
            || !identities.screenshot_safe
        {
            return Err("native-screenshot-authenticated-page-or-sensitive-content-denied");
        }
        *last_check_sequence = request.check_sequence;
        let captured = capture_native_screenshot_on_ui(
            app,
            initial_url,
            request.page_generation,
            page_generation.clone(),
            stats.clone(),
        );
        let success = captured.is_ok()
            && page_generation.load(Ordering::Acquire) == request.page_generation
            && !stats.broken.load(Ordering::Acquire)
            && stats.pending.load(Ordering::Acquire) == 0;
        let screenshot = if success { captured.ok() } else { None };
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        let reply = ChildDomScreenshotReply {
            version: 2,
            kind: "screenshot-capture",
            session: &request.session,
            check_sequence: request.check_sequence,
            observation_id: request.observation_id,
            page_generation: request.page_generation,
            source_id: &request.source_id,
            state: if screenshot.is_some() {
                "CAPTURED"
            } else {
                "UNKNOWN"
            },
            format: "png",
            width: screenshot.as_ref().map(|v| v.2).unwrap_or(0),
            height: screenshot.as_ref().map(|v| v.3).unwrap_or(0),
            captured_at_ms: timestamp,
            sha256: screenshot.as_ref().map(|v| v.1.clone()),
            bytes_base64: screenshot.map(|v| v.0),
        };
        let frame = serde_json::to_vec(&reply).map_err(|_| "native-screenshot-reply-invalid")?;
        if frame.is_empty() || frame.len() > PRODUCTION_SCREENSHOT_CDP_LIMIT + 1024 {
            return Err("native-screenshot-reply-size-denied");
        }
        broker_write_frame(write, &frame).map_err(|_| "native-screenshot-reply-pipe")
    }

    fn service_parent_dom_recheck_frame(
        frame: &[u8],
        write: &mut File,
        scope: DomControlScope<'_>,
        last_observation_id: u64,
        last_check_sequence: &mut u64,
        identities: &mut NativeDomIdentity,
    ) -> Result<(), &'static str> {
        let DomControlScope {
            app,
            session,
            page_generation,
            stats,
            initial_url,
            ..
        } = scope;
        let (request, reference) = validate_dom_recheck_request(
            frame,
            session,
            *last_check_sequence,
            last_observation_id,
            page_generation.load(Ordering::Acquire),
            initial_url,
            identities,
        )?;
        // A valid request consumes the sequence even if the reference is stale
        // or COM fails. Duplicate/replayed checks cannot become fresh later.
        *last_check_sequence = request.check_sequence;
        let debug_replace_heading = {
            #[cfg(debug_assertions)]
            {
                request.debug_replace_heading == Some(true)
            }
            #[cfg(not(debug_assertions))]
            {
                false
            }
        };
        let debug_mutation_kind = {
            #[cfg(debug_assertions)]
            {
                request.debug_mutation_kind.clone()
            }
            #[cfg(not(debug_assertions))]
            {
                None
            }
        };
        #[cfg(debug_assertions)]
        if debug_replace_heading || debug_mutation_kind.is_some() {
            if identities.debug_mutation_used {
                return Err("debug-dom-replacement-already-consumed");
            }
            // Consume before COM dispatch. An uncertain response can never
            // authorize another replacement or an automatic retry.
            identities.debug_mutation_used = true;
        }
        let accepted = if let Some(reference) = reference {
            recheck_dom_on_ui(
                app,
                initial_url,
                request.page_generation,
                reference,
                page_generation.clone(),
                stats.clone(),
                DomRecheckMode {
                    debug_replace_heading,
                    debug_mutation_kind: debug_mutation_kind.clone(),
                    activate_exact_click: false,
                    activate_popup_click: false,
                    approved_link_destination: None,
                },
            )
            .map(|result| result.0)
            .unwrap_or(false)
        } else {
            false
        };
        let accepted = accepted
            && page_generation.load(Ordering::Acquire) == request.page_generation
            && !stats.broken.load(Ordering::Acquire)
            && stats.pending.load(Ordering::Acquire) == 0;
        let closed = dom_recheck_reply(&request, accepted);
        #[cfg(debug_assertions)]
        let closed = {
            let mut closed = closed;
            if (debug_replace_heading || debug_mutation_kind.is_some()) && accepted {
                closed.state = "MUTATED";
            }
            closed
        };
        let reply = serde_json::to_vec(&closed).map_err(|_| "recheck-reply-invalid")?;
        if reply.is_empty() || reply.len() > 1024 {
            return Err("recheck-reply-bounds");
        }
        broker_write_frame(write, &reply).map_err(|_| "recheck-pipe-failed")
    }

    // Production-host implementation, but NOT a model or Tauri action tool.
    // Only the already authenticated and attested parent broker can send this
    // frame. Its central approval owner must mint the one-use approval ID
    // BEFORE sending; the release public action gate stays closed until that
    // parent transaction is integrated and physically tested.
    fn service_parent_dom_action_frame(
        frame: &[u8],
        write: &mut File,
        scope: DomControlScope<'_>,
        last_observation_id: u64,
        last_check_sequence: &mut u64,
        identities: &mut NativeDomIdentity,
        used_approval_ids: &mut HashSet<String>,
    ) -> Result<(), &'static str> {
        let DomControlScope {
            app,
            session,
            popup_slot,
            network_admission,
            page_generation,
            stats,
            initial_url,
        } = scope;
        let (request, reference) = validate_dom_action_request(
            frame,
            session,
            *last_check_sequence,
            last_observation_id,
            page_generation.load(Ordering::Acquire),
            initial_url,
            identities,
        )?;
        // Burn the shared native command sequence for every syntactically
        // authorized attempt, including DENIED_TARGET / STALE / UNKNOWN.
        *last_check_sequence = request.check_sequence;
        // The parent's central approval witness is single-use. Even a fresh
        // observation and sequence must not re-authorize a consumed ID.
        consume_dom_approval_id(used_approval_ids, &request.approval_id)?;
        let payload_sha256 = validated_dom_action_payload_digest(&request)?;
        // Any subsequent action revokes an earlier unconsumed popup grant.
        popup_slot
            .lock()
            .map_err(|_| "popup-expectation-lock")?
            .revoke();
        let option = if request.action == "select" {
            request
                .option_index
                .zip(request.option_ordinal)
                .and_then(|(index, ordinal)| identities.reference_at(index, ordinal).ok())
                .filter(|option| {
                    identities
                        .check_reference(option, request.observation_id, request.page_generation)
                        .is_ok()
                })
        } else {
            None
        };
        let form = if request.action == "submit" {
            request
                .form_index
                .zip(request.form_ordinal)
                .and_then(|(index, ordinal)| identities.reference_at(index, ordinal).ok())
                .filter(|form| {
                    identities
                        .check_reference(form, request.observation_id, request.page_generation)
                        .is_ok()
                })
        } else {
            None
        };
        let (state, target_url_sha256, stale_reason) = match reference {
            None => ("STALE", None, Some("binding-missing")),
            Some(reference)
                if !(matches!(request.action.as_str(), "click" | "popup-click")
                    && identities.may_click(&reference)
                    || request.action == "submit"
                        && form
                            .as_ref()
                            .is_some_and(|form| identities.may_submit(&reference, form))
                    || !matches!(request.action.as_str(), "click" | "popup-click")
                        && request.action != "submit"
                        && identities.may_control(
                            &request.action,
                            &reference,
                            option.as_ref(),
                        )) =>
            {
                ("DENIED_TARGET", None, None)
            }
            Some(reference) => {
                if request.action == "popup-click" {
                    popup_slot
                        .lock()
                        .map_err(|_| "popup-expectation-lock")?
                        .arm(&request.approval_id, request.page_generation);
                }
                if request.action == "click" {
                    // Host owns both WebView2 event gates. A parent-consumed
                    // central action has supplied one exact approved href;
                    // the fixed original-node COM script must *again* match
                    // that href before the sole node.click(). This grant is
                    // never created by an untrusted renderer resource event.
                    network_admission.arm_one_use_successor(
                        request.approved_destination.as_deref()
                            .ok_or("action-original-link-destination-unapproved")?,
                        initial_url,
                        request.page_generation,
                        &request.approval_id,
                    )?;
                }
                let outcome = if matches!(request.action.as_str(), "click" | "popup-click") {
                    recheck_dom_on_ui(
                        app,
                        initial_url,
                        request.page_generation,
                        reference,
                        page_generation,
                        stats,
                        DomRecheckMode {
                            debug_replace_heading: false,
                            debug_mutation_kind: None,
                            activate_exact_click: request.action == "click",
                            activate_popup_click: request.action == "popup-click",
                            approved_link_destination: request.approved_destination.clone(),
                        },
                    )
                } else {
                    exact_control_action_on_ui(
                        app,
                        initial_url,
                        request.page_generation,
                        reference,
                        ExactControlAction {
                            action: request.action.clone(),
                            text: request.text.clone(),
                            option_slot: if request.action == "submit" {
                                form.as_ref().map(|retained_form| retained_form.slot)
                            } else {
                                option.as_ref().map(|ref_option| ref_option.slot)
                            },
                            delta_y: request.delta_y,
                        },
                        page_generation,
                        stats,
                    )
                    .map(|dispatched| (dispatched, None, None))
                };
                // The single-use native reference is consumed regardless of
                // a missing COM ACK. A later request must freshly observe;
                // an ambiguous action must NEVER be automatically retried.
                match outcome {
                    // Submit is a validation-only fixed script. Do not trust
                    // even a forged/malformed positive CDP boolean to promote
                    // it to an effect acknowledgement before POST/GET-write
                    // authority and independent effect proof exist.
                    Ok((true, _, _)) if request.action == "submit" => ("UNKNOWN", None, None),
                    Ok((true, digest, _))
                        if !matches!(request.action.as_str(), "click" | "popup-click")
                            || digest.is_some() =>
                    {
                        ("DISPATCHED", digest, None)
                    }
                    Ok((false, _, _)) if request.action == "submit" =>
                        ("DENIED_TARGET", None, None),
                    Ok((false, _, reason)) =>
                        ("STALE", None, Some(reason.unwrap_or("recheck-rejected"))),
                    _ => ("UNKNOWN", None, None),
                }
            }
        };
        if request.action == "popup-click" {
            popup_slot
                .lock()
                .map_err(|_| "popup-expectation-lock")?
                .finish(
                    &request.approval_id,
                    if state == "DISPATCHED" {
                        target_url_sha256.clone()
                    } else {
                        None
                    },
                );
        }
        if request.action == "click" && state != "DISPATCHED" {
            // No COM-confirmed activation: do not let a later coincidental
            // navigation consume a stale permission. If a native event has
            // already claimed it, keep the effect UNKNOWN and fail closed.
            network_admission.revoke_unclaimed_successor();
        }
        if identities.observation_id == request.observation_id {
            identities.invalidate(request.observation_id, request.page_generation);
        }
        let reply = ChildDomActionReply {
            version: 2,
            kind: "element-action",
            session: &request.session,
            check_sequence: request.check_sequence,
            observation_id: request.observation_id,
            page_generation: request.page_generation,
            source_id: &request.source_id,
            index: request.index,
            ordinal: request.ordinal,
            action: &request.action,
            approval_id: &request.approval_id,
            state,
            stale_reason,
            target_url_sha256: target_url_sha256.as_deref(),
            payload_sha256: payload_sha256.as_deref(),
        };
        let bytes = serde_json::to_vec(&reply).map_err(|_| "action-reply-invalid")?;
        if bytes.is_empty() || bytes.len() > 1024 {
            return Err("action-reply-bounds");
        }
        broker_write_frame(write, &bytes).map_err(|_| "action-pipe-failed")
    }

    /// Read a parent control frame ONLY while the single broker pipe worker
    /// is idle, after the parent attested the native browser/renderer. Both
    /// pipes are the same inherited, non-inheritable sealed handles already
    /// used for the approved TF3 GET path; no new listening endpoint exists.
    fn service_parent_dom_control(
        read: &mut File,
        write: &mut File,
        scope: DomControlScope<'_>,
        last_observation_id: &mut u64,
        last_check_sequence: &mut u64,
        identities: &mut NativeDomIdentity,
        used_approval_ids: &mut HashSet<String>,
    ) -> Result<(), &'static str> {
        let frame = broker_read_frame(read, PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "observation-request-invalid")?;
        // Reject invalid session/nonce, duplicate ID, unrecognized version,
        // oversized frame, and any unknown fields BEFORE invoking WebView2.
        // An invalid authentication/binding kills the broker channel.
        if frame.is_empty() || frame.len() > 1024 {
            return Err("observation-request-bounds");
        }
        let discriminator: serde_json::Value =
            serde_json::from_slice(&frame).map_err(|_| "observation-request-invalid")?;
        if discriminator.get("kind").and_then(|v| v.as_str()) == Some("recheck-element") {
            return service_parent_dom_recheck_frame(
                &frame,
                write,
                scope,
                *last_observation_id,
                last_check_sequence,
                identities,
            );
        }
        if discriminator.get("kind").and_then(|v| v.as_str()) == Some("act-element") {
            return service_parent_dom_action_frame(
                &frame,
                write,
                scope,
                *last_observation_id,
                last_check_sequence,
                identities,
                used_approval_ids,
            );
        }
        if discriminator.get("kind").and_then(|v| v.as_str()) == Some("capture-form") {
            return service_parent_form_capture_frame(
                &frame,
                write,
                scope,
                *last_observation_id,
                last_check_sequence,
                identities,
            );
        }
        if discriminator.get("kind").and_then(|v| v.as_str()) == Some("capture-link") {
            return service_parent_link_capture_frame(
                &frame,
                write,
                scope,
                *last_observation_id,
                last_check_sequence,
                identities,
            );
        }
        if discriminator.get("kind").and_then(|v| v.as_str()) == Some("capture-popup") {
            return service_parent_popup_capture_frame(&frame, write, scope, last_check_sequence);
        }
        if discriminator.get("kind").and_then(|v| v.as_str()) == Some("capture-screenshot") {
            return service_parent_screenshot_frame(
                &frame,
                write,
                scope,
                *last_observation_id,
                last_check_sequence,
                identities,
            );
        }
        let DomControlScope {
            app,
            session,
            page_generation,
            stats,
            initial_url,
            ..
        } = scope;
        let request: ParentDomRequest =
            serde_json::from_slice(&frame).map_err(|_| "observation-request-invalid")?;
        if request.version != 2
            || request.kind != "observe-dom"
            || request.session != session
            || request.observation_id == 0
            || request.observation_id > PRODUCTION_DOM_MAX_REQUESTS
            || request.observation_id != last_observation_id.saturating_add(1)
            || request.source_id.len() != 64
            || !request
                .source_id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err("observation-session-or-id-denied");
        }
        // Even a denied, correctly authenticated request consumes its ID.
        // Repeating that frame can never yield a later page's observation.
        *last_observation_id = request.observation_id;
        identities.invalidate(request.observation_id, request.page_generation);
        let generation = page_generation.load(Ordering::Acquire);
        let preliminary = validate_dom_request(
            &frame,
            session,
            request.observation_id - 1,
            generation,
            initial_url,
        )
        .err()
        .map(public_dom_denial);
        let captured = if let Some(reason) = preliminary {
            Err(reason)
        } else if stats.broken.load(Ordering::Acquire) || stats.pending.load(Ordering::Acquire) != 0
        {
            Err("dom-unavailable")
        } else {
            observe_dom_on_ui(
                app,
                initial_url,
                request.page_generation,
                page_generation.clone(),
                stats.clone(),
                {
                    #[cfg(debug_assertions)]
                    { request.debug_baseline_probe == Some(true) }
                    #[cfg(not(debug_assertions))]
                    { false }
                },
            )
            .map_err(public_dom_denial)
        };
        let observed = captured.and_then(|capture| {
            if page_generation.load(Ordering::Acquire) != request.page_generation
                || stats.broken.load(Ordering::Acquire)
                || stats.pending.load(Ordering::Acquire) != 0
            {
                return Err("page-stale");
            }
            identities.bind(&capture).map_err(public_dom_denial)?;
            Ok(capture.snapshot)
        });
        let (snapshot, reason) = match &observed {
            Ok(structure) => (Some(structure), None),
            Err(reason) => (None, Some(*reason)),
        };
        let reply = dom_reply(&request, snapshot, reason);
        let encoded = serde_json::to_vec(&reply).map_err(|_| "observation-result-invalid")?;
        let frame = if page_generation.load(Ordering::Acquire) != request.page_generation
            || stats.broken.load(Ordering::Acquire)
            || stats.pending.load(Ordering::Acquire) != 0
        {
            identities.invalidate(request.observation_id, request.page_generation);
            serde_json::to_vec(&dom_reply(&request, None, Some("page-stale")))
                .map_err(|_| "observation-result-invalid")?
        } else if encoded.is_empty() || encoded.len() > PRODUCTION_DOM_FRAME_LIMIT {
            identities.invalidate(request.observation_id, request.page_generation);
            serde_json::to_vec(&dom_reply(&request, None, Some("bounds-exceeded")))
                .map_err(|_| "observation-result-invalid")?
        } else {
            encoded
        };
        broker_write_frame(write, &frame).map_err(|_| "observation-pipe-failed")?;
        Ok(())
    }

    fn service_parent_popup_capture_frame(
        frame: &[u8],
        write: &mut File,
        scope: DomControlScope<'_>,
        last_check_sequence: &mut u64,
    ) -> Result<(), &'static str> {
        let DomControlScope {
            session,
            popup_slot,
            page_generation,
            stats,
            initial_url,
            ..
        } = scope;
        let request: ParentPopupCaptureRequest =
            serde_json::from_slice(frame).map_err(|_| "popup-capture-request-invalid")?;
        if request.version != 2
            || request.kind != "capture-popup"
            || request.session != session
            || request.check_sequence == 0
            || request.check_sequence > PRODUCTION_DOM_MAX_CHECKS
            || request.check_sequence != last_check_sequence.saturating_add(1)
            || request.page_generation == 0
            || request.page_generation != page_generation.load(Ordering::Acquire)
            || !popup_destination_supported(&request.expected_url)
        {
            return Err("popup-capture-owner-or-target-denied");
        }
        *last_check_sequence = request.check_sequence;
        // Never return an intent on a still-pending resource, stale native
        // document or broker failure; the consumed slot cannot be replayed.
        let capture = if !stats.broken.load(Ordering::Acquire)
            && stats.pending.load(Ordering::Acquire) == 0
        {
            popup_slot.lock().ok().and_then(|mut slot| slot.consume())
        } else {
            None
        };
        let accepted = capture
            .filter(|candidate| {
                candidate.page_generation == request.page_generation
                    && candidate.source_url == initial_url
                    && candidate.destination == request.expected_url
                    && page_generation.load(Ordering::Acquire) == request.page_generation
            })
            .and_then(|candidate| {
                let remaining = popup_remaining_lifetime_ms(candidate.recorded_at, Instant::now())?;
                Some((candidate, remaining))
            });
        let reply = ChildPopupCaptureReply {
            version: 2,
            kind: "popup-capture",
            session,
            check_sequence: request.check_sequence,
            page_generation: request.page_generation,
            state: if accepted.is_some() {
                "CAPTURED"
            } else {
                "DENIED"
            },
            intent_id: accepted.as_ref().map(|(v, _)| v.id.clone()),
            destination: accepted.as_ref().map(|(v, _)| v.destination.clone()),
            source_sha256: accepted
                .as_ref()
                .map(|(v, _)| format!("{:x}", Sha256::digest(v.source_url.as_bytes()))),
            remaining_lifetime_ms: accepted.as_ref().map(|(_, remaining)| *remaining),
        };
        let bytes = serde_json::to_vec(&reply).map_err(|_| "popup-capture-reply-invalid")?;
        if bytes.is_empty() || bytes.len() > 4096 {
            return Err("popup-capture-reply-bounds");
        }
        broker_write_frame(write, &bytes).map_err(|_| "popup-capture-reply-pipe")
    }

    // The host offers an exclusive control slot; the parent can only decline
    // or claim that exact slot. The host reads one v2 command only after the
    // claim, never while an outstanding v1 GET expects its exact parent reply.
    // A missing/malformed choice terminates the broker, not a retryable turn.
    fn validate_control_turn_choice(
        frame: &[u8],
        session: &str,
        turn_id: u64,
    ) -> Result<bool, &'static str> {
        let choice: ParentControlTurnChoice =
            serde_json::from_slice(frame).map_err(|_| "control-turn-choice-invalid")?;
        if choice.version != 2 || choice.session != session || choice.turn_id != turn_id {
            return Err("control-turn-choice-stale");
        }
        match choice.kind.as_str() {
            "control-turn-continue" => Ok(false),
            "control-turn-claim" => Ok(true),
            _ => Err("control-turn-choice-kind-denied"),
        }
    }

    struct DomControlState<'a> {
        last_observation_id: &'a mut u64,
        last_check_sequence: &'a mut u64,
        identities: &'a mut NativeDomIdentity,
        used_approval_ids: &'a mut HashSet<String>,
    }

    fn service_parent_control_turn(
        read: &mut File,
        write: &mut File,
        scope: DomControlScope<'_>,
        turn_id: u64,
        state: DomControlState<'_>,
    ) -> Result<(), &'static str> {
        if scope.stats.broken.load(Ordering::Acquire)
            || scope.stats.pending.load(Ordering::Acquire) != 0
        {
            return Err("control-turn-not-idle");
        }
        let offer = ChildControlTurnOffer {
            version: 2,
            kind: "control-turn-offer",
            session: scope.session,
            turn_id,
        };
        let bytes = serde_json::to_vec(&offer).map_err(|_| "control-turn-offer-invalid")?;
        broker_write_frame(write, &bytes).map_err(|_| "control-turn-offer-pipe-failed")?;
        let choice = broker_read_frame(read, PRODUCTION_DOM_DEADLINE)
            .map_err(|_| "control-turn-choice-timeout-or-pipe-failed")?;
        if validate_control_turn_choice(&choice, scope.session, turn_id)? {
            service_parent_dom_control(
                read,
                write,
                scope,
                state.last_observation_id,
                state.last_check_sequence,
                state.identities,
                state.used_approval_ids,
            )?;
        }
        Ok(())
    }

    fn broker_reply(bytes: &[u8], nonce: &str, id: u64) -> Result<BrokerPayload, &'static str> {
        let reply: BrokerReply =
            serde_json::from_slice(bytes).map_err(|_| "malformed broker reply")?;
        if reply.version != 1 {
            return Err("broker reply version mismatch");
        }
        if reply.session != nonce {
            return Err("broker reply session mismatch");
        }
        if reply.request_id != id {
            return Err("broker reply requestId mismatch");
        }
        if reply.control_turns.is_some()
            && (id != 0 || reply.control_turns != Some(true) || reply.status != 204)
        {
            return Err("broker control-turn negotiation denied");
        }
        if !(200..=599).contains(&reply.status) || (300..400).contains(&reply.status) {
            // No Location header is part of protocol v1. A 3xx without a
            // synthetic redirect target must never reach the network stack.
            return Err("unsupported broker status");
        }
        if reply.content_type.len() > 96
            || !reply
                .content_type
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/+-._".contains(&b))
            || !matches!(
                reply.content_type.as_str(),
                "text/html"
                    | "text/plain"
                    | "text/css"
                    | "application/javascript"
                    | "application/x-javascript"
                    | "text/javascript"
                    | "application/json"
                    | "image/png"
                    | "image/jpeg"
                    | "image/gif"
                    | "image/webp"
                    | "image/avif"
                    | "image/svg+xml"
                    | "font/woff"
                    | "font/woff2"
                    | "application/font-woff"
                    | "application/font-woff2"
                    | "application/vnd.ms-fontobject"
                    | "font/ttf"
                    | "font/otf"
                    | "application/octet-stream"
            )
        {
            return Err("unsupported broker content type");
        }
        if reply.error.as_deref().is_some_and(|e| !e.is_empty()) {
            return Ok(BrokerPayload::denied(reply.status.max(400)));
        }
        let body = BASE64
            .decode(reply.body_base64.as_bytes())
            .map_err(|_| "bad broker base64")?;
        if body.len() > BROKER_FRAME_LIMIT {
            return Err("broker response body exceeds cap");
        }
        Ok(BrokerPayload {
            status: reply.status,
            content_type: reply.content_type,
            body,
            synthetic: false,
            binding: None,
        })
    }

    fn broker_owned_url(url: &str, port: u16, nonce: &str) -> bool {
        [
            "document",
            "css",
            "script",
            "image",
            "iframe",
            "fetch",
            "xhr",
            "redirect-ok",
            "redirect-private",
            "deny",
        ]
        .iter()
        .any(|name| url == format!("http://127.0.0.1:{port}/{name}/broker/{nonce}"))
    }

    unsafe fn broker_set_response(
        args: &ICoreWebView2WebResourceRequestedEventArgs,
        environment: &ICoreWebView2Environment,
        payload: &BrokerPayload,
    ) -> windows::core::Result<()> {
        let stream = if payload.body.is_empty() {
            None
        } else {
            Some(
                SHCreateMemStream(Some(&payload.body))
                    .ok_or_else(windows::core::Error::from_win32)?,
            )
        };
        let status = HSTRING::from(match payload.status {
            200..=299 => "OK",
            400..=499 => "Blocked",
            _ => "Broker Error",
        });
        let headers = HSTRING::from(format!(
            "Content-Type: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n",
            payload.content_type
        ));
        let response = environment.CreateWebResourceResponse(
            stream.as_ref(),
            payload.status as i32,
            &status,
            &headers,
        )?;
        args.SetResponse(&response)
    }

    fn broker_deny_on_ui(
        args: &ICoreWebView2WebResourceRequestedEventArgs,
        environment: &ICoreWebView2Environment,
        status: u16,
        trace: &StartupTrace,
        stats: &BrokerStats,
    ) -> windows::core::Result<()> {
        stats.denied.fetch_add(1, Ordering::Relaxed);
        let payload = BrokerPayload::denied(status);
        match unsafe { broker_set_response(args, environment, &payload) } {
            Ok(()) => {
                // Synchronous handlers have no outstanding COM deferral.
                stats.note_com_response(&payload);
                Ok(())
            }
            Err(error) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                stats.broken.store(true, Ordering::Release);
                trace.error(
                    "broker.deny.set.failed",
                    &format!("HRESULT {}", error.code().0),
                );
                // Returning an error without an installed WebView2 response
                // could permit browser-network fallback. This standalone,
                // zero-capability acceptance host must terminate instead.
                std::process::exit(1)
            }
        }
    }

    // A missing native event argument or failed COM veto is not a denial.
    // Returning Ok/Err to WebView2 could still let a popup, download or site
    // permission take its default path. Terminate the confined owned host
    // synchronously before returning control to the browser.
    fn production_fatal_feature_veto(
        trace: &StartupTrace,
        stats: &BrokerStats,
        stage: &'static str,
    ) -> ! {
        stats.errors.fetch_add(1, Ordering::Relaxed);
        stats.broken.store(true, Ordering::Release);
        trace.error(
            stage,
            "native feature veto not confirmed; fail-closed host termination",
        );
        std::process::exit(1)
    }

    fn broker_finish_on_ui(
        id: u64,
        mut payload: BrokerPayload,
        trace: &StartupTrace,
        stats: &BrokerStats,
        page_generation: &AtomicU64,
        phase_a: &PhaseA,
    ) -> Option<u16> {
        BROKER_PENDING.with(|pending| {
            let Some(pending) = pending.borrow_mut().remove(&id) else {
                // An earlier timeout may already have drained this pending
                // request. Ignore an obsolete late dispatcher, never install
                // its response into a newer page or request.
                trace.record(
                    "broker.pending.stale",
                    "late or already drained COM request ignored",
                );
                phase_a.suppressed_late.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            stats.pending.fetch_sub(1, Ordering::Relaxed);
            if !payload.synthetic
                && !payload
                    .binding
                    .as_ref()
                    .is_some_and(|binding| broker_binding_matches(id, &pending, binding))
            {
                trace.error(
                    "broker.reply.native_binding",
                    "request session URL or page identity rejected",
                );
                stats.errors.fetch_add(1, Ordering::Relaxed);
                stats.broken.store(true, Ordering::Release);
                phase_a.stale_page_denied.fetch_add(1, Ordering::Relaxed);
                payload = BrokerPayload::denied(502);
            }
            if broker_reply_must_be_denied(
                payload.synthetic,
                stats.broken.load(Ordering::Acquire),
                pending.page_generation,
                page_generation.load(Ordering::Acquire),
            ) {
                trace.error(
                    "broker.response.stale_page",
                    "late reply invalidated by fault or navigation",
                );
                stats.errors.fetch_add(1, Ordering::Relaxed);
                stats.broken.store(true, Ordering::Release);
                phase_a.stale_page_denied.fetch_add(1, Ordering::Relaxed);
                payload = BrokerPayload::denied(502);
            }
            if !payload.synthetic && (200..=299).contains(&payload.status) {
                if let Some(ProductionResource::Passive(mime)) = pending.production_resource {
                    if !mime.contains(&payload.content_type.as_str()) {
                        trace.record(
                            "production.resource.mime-denied",
                            "passive response MIME differs from admitted extension/context",
                        );
                        stats.denied.fetch_add(1, Ordering::Relaxed);
                        payload = BrokerPayload::denied(403);
                    }
                }
            }
            if let Err(error) =
                unsafe { broker_set_response(&pending.args, &pending.environment, &payload) }
            {
                trace.error(
                    "broker.response.set.failed",
                    &format!("HRESULT {}", error.code().0),
                );
                stats.errors.fetch_add(1, Ordering::Relaxed);
                stats.broken.store(true, Ordering::Release);
                payload = BrokerPayload::denied(502);
                if let Err(fallback_error) =
                    unsafe { broker_set_response(&pending.args, &pending.environment, &payload) }
                {
                    trace.error(
                        "broker.response.fallback.failed",
                        &format!("HRESULT {}", fallback_error.code().0),
                    );
                    // Do not Complete() a deferral with no installed response:
                    // WebView2 may otherwise continue through its own stack.
                    std::process::exit(1);
                }
            }
            if let Err(error) = unsafe { pending.deferral.Complete() } {
                trace.error(
                    "broker.deferral.complete.failed",
                    &format!("HRESULT {}", error.code().0),
                );
                stats.errors.fetch_add(1, Ordering::Relaxed);
                stats.broken.store(true, Ordering::Release);
                std::process::exit(1);
            }
            // This is the first point at which a deferred response can be
            // recorded as successfully answered by WebView2.
            stats.note_com_response(&payload);
            stats.answered.fetch_add(1, Ordering::Release);
            Some(payload.status)
        })
    }

    fn broker_binding_matches(
        id: u64,
        pending: &PendingBrokerRequest,
        binding: &BrokerBinding,
    ) -> bool {
        broker_binding_matches_values(
            id,
            &pending.session,
            &pending.url,
            pending.page_generation,
            binding,
        )
    }

    fn broker_binding_matches_values(
        id: u64,
        session: &str,
        url: &str,
        generation: u64,
        binding: &BrokerBinding,
    ) -> bool {
        binding.request_id == id
            && binding.session == session
            && binding.url == url
            && binding.page_generation == generation
    }

    fn broker_reply_must_be_denied(
        synthetic: bool,
        broken: bool,
        request_generation: u64,
        current_generation: u64,
    ) -> bool {
        request_generation != current_generation || (broken && !synthetic)
    }

    fn broker_drain_on_ui(
        id: u64,
        failed_response: BrokerPayload,
        trace: &StartupTrace,
        stats: &BrokerStats,
        page_generation: &AtomicU64,
        phase_a: &PhaseA,
    ) {
        // A fatal pipe/session failure revokes the entire pending set, not
        // merely the request which happened to be active in the pipe worker.
        let others: Vec<u64> = BROKER_PENDING.with(|pending| {
            pending
                .borrow()
                .keys()
                .copied()
                .filter(|other| *other != id)
                .collect()
        });
        let status = if failed_response.status == 504 {
            504
        } else {
            502
        };
        broker_finish_on_ui(id, failed_response, trace, stats, page_generation, phase_a);
        for other in others {
            broker_finish_on_ui(
                other,
                BrokerPayload::denied(status),
                trace,
                stats,
                page_generation,
                phase_a,
            );
        }
    }

    fn broker_drain_all_on_ui(
        status: u16,
        trace: &StartupTrace,
        stats: &BrokerStats,
        page_generation: &AtomicU64,
        phase_a: &PhaseA,
    ) -> usize {
        let ids: Vec<u64> =
            BROKER_PENDING.with(|pending| pending.borrow().keys().copied().collect());
        for id in &ids {
            broker_finish_on_ui(
                *id,
                BrokerPayload::denied(status),
                trace,
                stats,
                page_generation,
                phase_a,
            );
        }
        ids.len()
    }

    fn dispatch_grouped_stale_navigation(
        core: &ICoreWebView2,
        fault: BrokerFault,
        stats: &BrokerStats,
        generation: &AtomicU64,
        phase: &PhaseA,
        trace: &StartupTrace,
        old_generation: u64,
    ) -> bool {
        if !fault.grouped_stale()
            || old_generation == 0
            || generation.load(Ordering::Acquire) != old_generation
            || stats.pending.load(Ordering::Acquire) != 1
            || !phase.triggered.load(Ordering::Acquire)
            || phase
                .grouped_navigation_requested
                .swap(true, Ordering::AcqRel)
        {
            trace.error(
                "broker.phase-a.grouped.stale-preflight",
                "real pending native generation binding unavailable",
            );
            return false;
        }
        // Navigate the real controller to the networkless successor. The
        // event handler must observe NavigationStarting and increment the
        // native epoch before it emits the parent-release marker. Merely
        // incrementing an AtomicU64 here is NOT sufficient proof.
        match unsafe { core.Navigate(&HSTRING::from("about:blank")) } {
            Ok(()) => {
                phase.navigation_attempted.fetch_add(1, Ordering::AcqRel);
                trace.record(
                    "broker.phase-a.grouped.stale-navigation-dispatched",
                    "controlled networkless successor navigation accepted by native COM",
                );
                true
            }
            Err(error) => {
                trace.error(
                    "broker.phase-a.grouped.stale-navigation-failed",
                    &format!("HRESULT {}", error.code().0),
                );
                false
            }
        }
    }

    /// A bounded fixture-only native action, never a model-supplied script.
    /// The separately owned parent first attests the real dependent broker
    /// descriptor and BOTH original browser/renderer process handles. Only
    /// then can the monitor dispatch this one UI-apartment operation.
    struct GroupedFixtureCompletion {
        trace: Arc<StartupTrace>,
        stats: Arc<BrokerStats>,
        page_generation: Arc<AtomicU64>,
        phase: Arc<PhaseA>,
        completed: Arc<AtomicBool>,
    }

    fn dispatch_grouped_phase_a_action(
        app: &tauri::AppHandle,
        fault: BrokerFault,
        expected_document_url: String,
        completion: GroupedFixtureCompletion,
    ) -> Result<(), String> {
        let GroupedFixtureCompletion {
            trace,
            stats,
            page_generation,
            phase,
            completed,
        } = completion;
        if !fault.grouped_dependent_action() {
            return Err("not a grouped fixture action".into());
        }
        let window = app
            .get_webview_window("browser-host")
            .ok_or("native grouped fixture controller missing")?;
        window.with_webview(move |native| {
            let core = match unsafe { native.controller().CoreWebView2() } {
                Ok(core) => core,
                Err(_) => {
                    stats.broken.store(true, Ordering::Release);
                    trace.error("broker.phase-a.grouped.core-failed", "native controller unavailable");
                    broker_drain_all_on_ui(502, &trace, &stats, &page_generation, &phase);
                    return;
                }
            };
            let finish = |status: u16, verified_native_action: bool| {
                let drained = broker_drain_all_on_ui(status, &trace, &stats, &page_generation, &phase);
                stats.broken.store(true, Ordering::Release);
                if verified_native_action && drained >= if fault == BrokerFault::MultiPendingShutdown { 2 } else { 1 } {
                    stats.fault_triggered.store(true, Ordering::Release);
                    if matches!(fault, BrokerFault::RendererFetchCancel | BrokerFault::RendererXhrCancel) {
                        stats.cancelled.fetch_add(1, Ordering::Relaxed);
                        phase.cancelled_pending.fetch_add(drained as u64, Ordering::Relaxed);
                    }
                    if matches!(fault, BrokerFault::PageClosePending | BrokerFault::SessionClosePending
                        | BrokerFault::MultiPendingShutdown) {
                        page_generation.fetch_add(1, Ordering::AcqRel);
                    }
                    phase.note(fault.dependent_terminal_event());
                    trace.record(fault.dependent_terminal_stage(),
                        "fixed native action and all pending COM deferrals completed");
                    completed.store(true, Ordering::Release);
                } else {
                    trace.error("broker.phase-a.grouped.incomplete",
                        "native action or COM completion missing; fixture remains failed");
                }
            };
            match fault {
                BrokerFault::BrokerProcessKill => {
                    // The separately owned parent uses a *real distinct*
                    // broker writer process. Do not simulate EOF, complete
                    // the pending WebView2 deferral or terminate a process
                    // here. The parent must kill its original retained
                    // helper HANDLE only after this exact native arm marker.
                    if stats.pending.load(Ordering::Acquire) != 1 {
                        trace.error("broker.phase-a.broker-process-kill.preflight",
                            "exact single live dependent COM deferral unavailable");
                        return;
                    }
                    trace.record(fault.dependent_arm_stage(),
                        "original dependent native COM deferral still pending; parent broker helper kill authorized");
                }
                BrokerFault::NavigationStale
                | BrokerFault::SnapshotStale
                | BrokerFault::ElementStale => {
                    let mut source = PWSTR::null();
                    let old_epoch = page_generation.load(Ordering::Acquire);
                    if unsafe { core.Source(&mut source) }.is_err()
                        || take_pwstr(source) != expected_document_url
                        || stats.pending.load(Ordering::Acquire) != 1
                        || old_epoch == 0
                    {
                        trace.error("broker.phase-a.grouped.old-source-unverified",
                            "native old fixture source, epoch or pending COM deferral absent");
                        return;
                    }
                    if !fault.grouped_semantic() {
                        let _ = dispatch_grouped_stale_navigation(
                            &core, fault, &stats, &page_generation, &phase, &trace, old_epoch);
                        return;
                    }
                    // The old snapshot/element must be physically read from
                    // the actual old renderer BEFORE its native navigation.
                    // No accessible names, raw HTML, URLs or form fields cross
                    // this COM callback; only compiled-in tag/role structure.
                    let completed_core = core.clone();
                    let completed_stats = stats.clone();
                    let completed_generation = page_generation.clone();
                    let completed_phase = phase.clone();
                    let completed_trace = trace.clone();
                    let completed_url = expected_document_url.clone();
                    let completion = ExecuteScriptCompletedHandler::create(Box::new(
                        move |hr, output| {
                            let verified = (|| -> Result<u32, &'static str> {
                                if hr.is_err() {
                                    return Err("old semantic COM ExecuteScript failed");
                                }
                                let mut source = PWSTR::null();
                                if unsafe { completed_core.Source(&mut source) }.is_err()
                                    || take_pwstr(source) != completed_url
                                    || completed_stats.pending.load(Ordering::Acquire) != 1
                                    || completed_generation.load(Ordering::Acquire) != old_epoch
                                {
                                    return Err("old semantic source/epoch/COM pending changed");
                                }
                                grouped_old_button_from_native_dom(&output)
                            })();
                            match verified {
                                Ok(index) => {
                                    completed_phase.old_button_index.store(u64::from(index), Ordering::Release);
                                    completed_phase.old_semantic_generation.store(old_epoch, Ordering::Release);
                                    completed_phase.semantic_snapshot_observed.store(true, Ordering::Release);
                                    completed_phase.note("original-semantic-snapshot-bound-to-old-generation");
                                    completed_trace.record("broker.phase-a.grouped.old-semantic-verified",
                                        "real bounded old renderer DOM structure bound to native epoch and unique button");
                                    let _ = dispatch_grouped_stale_navigation(
                                        &completed_core, fault, &completed_stats, &completed_generation,
                                        &completed_phase, &completed_trace, old_epoch,
                                    );
                                }
                                Err(reason) => completed_trace.error(
                                    "broker.phase-a.grouped.old-semantic-failed", reason),
                            }
                            Ok(())
                        },
                    ));
                    if unsafe {
                        core.ExecuteScript(&HSTRING::from(PRODUCTION_DOM_JS), &completion)
                    }.is_err() {
                        trace.error("broker.phase-a.grouped.old-semantic-dispatch-failed",
                            "fixed compiled-in structural COM script unavailable");
                    }
                }
                BrokerFault::RendererFetchCancel | BrokerFault::RendererXhrCancel => {
                    let script = if fault == BrokerFault::RendererFetchCancel {
                        "globalThis.__clackPhaseAFetchAbort instanceof AbortController && (globalThis.__clackPhaseAFetchAbort.abort(), true)"
                    } else {
                        "globalThis.__clackPhaseAXhr instanceof XMLHttpRequest && (globalThis.__clackPhaseAXhr.abort(), true)"
                    };
                    let done_trace = trace.clone();
                    let done_stats = stats.clone();
                    let done_phase = phase.clone();
                    let done_generation = page_generation.clone();
                    let done_completed = completed.clone();
                    let completion = ExecuteScriptCompletedHandler::create(Box::new(move |result, json_result| {
                        let observed = result.is_ok() && json_result.trim() == "true";
                        let count = broker_drain_all_on_ui(
                            if observed { 503 } else { 502 },
                            &done_trace, &done_stats, &done_generation, &done_phase);
                        done_stats.broken.store(true, Ordering::Release);
                        if observed && count >= 1 {
                            done_stats.fault_triggered.store(true, Ordering::Release);
                            done_stats.cancelled.fetch_add(1, Ordering::Relaxed);
                            done_phase.cancelled_pending.fetch_add(count as u64, Ordering::Relaxed);
                            done_phase.note(fault.dependent_terminal_event());
                            done_trace.record(fault.dependent_terminal_stage(),
                                "actual fixed renderer abort returned true; COM 503 completion observed");
                            done_completed.store(true, Ordering::Release);
                        } else {
                            done_trace.error("broker.phase-a.grouped.abort-unverified",
                                "renderer abort did not return verified true or native COM remained unresolved");
                        }
                        Ok(())
                    }));
                    if unsafe { core.ExecuteScript(&HSTRING::from(script), &completion) }.is_err() {
                        finish(502, false);
                    }
                }
                BrokerFault::PageClosePending | BrokerFault::SessionClosePending => {
                    let stopped = unsafe { core.Stop() }.is_ok();
                    let drained = broker_drain_all_on_ui(if stopped {503} else {502},
                        &trace, &stats, &page_generation, &phase);
                    let closed = stopped && unsafe { native.controller().Close() }.is_ok();
                    stats.broken.store(true, Ordering::Release);
                    if closed && drained >= 1 {
                        stats.fault_triggered.store(true, Ordering::Release);
                        page_generation.fetch_add(1, Ordering::AcqRel);
                        phase.note(fault.dependent_terminal_event());
                        trace.record(fault.dependent_terminal_stage(),
                            "native page controller closed only after terminal pending COM deferral");
                        completed.store(true, Ordering::Release);
                    } else {
                        trace.error("broker.phase-a.grouped.close-unverified", "native page/session close or COM completion unsuccessful");
                    }
                }
                BrokerFault::MultiPendingShutdown => {
                    // Two owned dependent WebView2 GetDeferral objects remain
                    // pending when the parent signs the action barrier. Do
                    // not count a queued/forged parent frame as a COM response.
                    let stopped = unsafe { core.Stop() }.is_ok();
                    finish(if stopped { 503 } else { 502 }, stopped);
                }
                _ => {}
            }
        }).map_err(|_| "native grouped fixture UI dispatch refused".into())
    }

    /// Called only AFTER the original stale dependent COM deferral has
    /// completed with a native synthetic 502. A success needs a second,
    /// independent real renderer readback from the networkless successor;
    /// no state flag or timer is accepted as evidence of a new page.
    fn finish_grouped_stale_on_ui(
        app: &tauri::AppHandle,
        fault: BrokerFault,
        old_generation: u64,
        native_status: Option<u16>,
        completion: GroupedFixtureCompletion,
    ) {
        let GroupedFixtureCompletion {
            trace,
            stats,
            page_generation: generation,
            phase,
            completed,
        } = completion;
        let current = generation.load(Ordering::Acquire);
        if !fault.grouped_stale()
            || native_status != Some(502)
            || old_generation == 0
            || old_generation == current
            || !phase.grouped_navigation_observed.load(Ordering::Acquire)
            || phase.stale_page_denied.load(Ordering::Acquire) == 0
            || stats.pending.load(Ordering::Acquire) != 0
        {
            trace.error("broker.phase-a.grouped.stale-com-unverified",
                "old WebView2 deferral was not denied after an observed native page-generation change");
            return;
        }
        let Some(window) = app.get_webview_window("browser-host") else {
            trace.error(
                "broker.phase-a.grouped.successor-missing",
                "original WebView2 controller unavailable",
            );
            return;
        };
        let dispatched = window.with_webview(move |native| {
            let core = match unsafe { native.controller().CoreWebView2() } {
                Ok(core) => core,
                Err(_) => {
                    trace.error("broker.phase-a.grouped.successor-core-failed",
                        "native COM successor controller unavailable");
                    return;
                }
            };
            let mut actual_source = PWSTR::null();
            if unsafe { core.Source(&mut actual_source) }.is_err()
                || take_pwstr(actual_source) != "about:blank"
                || generation.load(Ordering::Acquire) != current
            {
                trace.error("broker.phase-a.grouped.successor-not-loaded",
                    "networkless successor source not independently observed");
                return;
            }
            let proof_core = core.clone();
            let proof_generation = generation.clone();
            let proof_phase = phase.clone();
            let proof_stats = stats.clone();
            let proof_trace = trace.clone();
            let proof_completed = completed.clone();
            let armed = ExecuteScriptCompletedHandler::create(Box::new(move |hr, output| {
                let mut current_source = PWSTR::null();
                if hr.is_err() || output.trim() != "true"
                    || unsafe { proof_core.Source(&mut current_source) }.is_err()
                    || take_pwstr(current_source) != "about:blank"
                    || proof_generation.load(Ordering::Acquire) != current
                    || proof_stats.pending.load(Ordering::Acquire) != 0
                {
                    proof_trace.error("broker.phase-a.grouped.successor-observer-failed",
                        "native successor mutation observer could not be armed and source-bound");
                    return Ok(());
                }
                // Attempt the EXACT old native page-generation/element
                // authorization check while a real MutationObserver is live
                // on the successor. A stale result must be rejected before
                // any click, input, navigation or arbitrary JS dispatch.
                if fault.grouped_semantic() {
                    let semantic_generation =
                        proof_phase.old_semantic_generation.load(Ordering::Acquire);
                    let button_index =
                        proof_phase.old_button_index.load(Ordering::Acquire);
                    let exact_denial = if fault == BrokerFault::SnapshotStale {
                        "stale-snapshot"
                    } else {
                        "stale-element"
                    };
                    if !proof_phase.semantic_snapshot_observed.load(Ordering::Acquire)
                        || semantic_generation != old_generation
                        || authorize_grouped_old_action(
                            fault, semantic_generation, button_index, current,
                        ) != Err(exact_denial)
                    {
                        proof_trace.error("broker.phase-a.grouped.stale-binding-unverified",
                            "no independently captured old DOM button/snapshot for stale native action");
                        return Ok(());
                    }
                }
                let readback_core = proof_core.clone();
                let readback_generation = proof_generation.clone();
                let readback_phase = proof_phase.clone();
                let readback_stats = proof_stats.clone();
                let readback_trace = proof_trace.clone();
                let readback_completed = proof_completed.clone();
                let readback = ExecuteScriptCompletedHandler::create(Box::new(move |hr, output| {
                    let mut source = PWSTR::null();
                    if hr.is_err() || output.trim() != "0"
                        || unsafe { readback_core.Source(&mut source) }.is_err()
                        || take_pwstr(source) != "about:blank"
                        || readback_generation.load(Ordering::Acquire) != current
                        || readback_stats.pending.load(Ordering::Acquire) != 0
                    {
                        readback_trace.error("broker.phase-a.grouped.successor-readback-failed",
                            "actual successor MutationObserver did not report zero mutation records");
                        return Ok(());
                    }
                    if let Ok(mut count) = readback_phase.successor_page_mutation_count.lock() {
                        // Derived exclusively from actual renderer-side
                        // MutationObserver.takeRecords(), not an assumed zero.
                        *count = Some(0);
                    } else {
                        readback_trace.error("broker.phase-a.grouped.successor-lock-failed",
                            "successor observer result state unavailable");
                        return Ok(());
                    }
                    if fault == BrokerFault::SnapshotStale {
                        readback_phase.stale_snapshot_rejected.store(true, Ordering::Release);
                        readback_phase.note("native-old-semantic-snapshot-rejected-before-action");
                    } else if fault == BrokerFault::ElementStale {
                        readback_phase.stale_element_rejected.store(true, Ordering::Release);
                        readback_phase.note("native-old-element-generation-rejected-before-action");
                    }
                    readback_phase.note("late-old-session-or-element-rejected-after-invalidation");
                    readback_stats.fault_triggered.store(true, Ordering::Release);
                    readback_trace.record(fault.dependent_terminal_stage(),
                        "original native COM502; stale page/element guard rejected; successor MutationObserver measured zero");
                    readback_completed.store(true, Ordering::Release);
                    Ok(())
                }));
                if unsafe {
                    proof_core.ExecuteScript(
                        &HSTRING::from(GROUPED_SUCCESSOR_READBACK_JS), &readback)
                }.is_err() {
                    proof_trace.error("broker.phase-a.grouped.successor-readback-dispatch-failed",
                        "fixed native successor MutationObserver readback could not dispatch");
                }
                Ok(())
            }));
            if unsafe { core.ExecuteScript(&HSTRING::from(GROUPED_SUCCESSOR_MUTATION_ARM_JS), &armed) }
                .is_err()
            {
                trace.error("broker.phase-a.grouped.successor-dispatch-failed",
                    "fixed native successor MutationObserver could not dispatch");
            }
        });
        if dispatched.is_err() {
            // No WebView2 callback => no synthetic positive receipt.
            // The bounded monitor watchdog remains authoritative.
        }
    }

    // The broker never opens sockets. One bounded pipe worker owns all frames;
    // COM deferrals are completed only on the original WebView2 UI apartment.
    fn run_brokered(
        args: Args,
        trace: Arc<StartupTrace>,
        token: TokenDetails,
        udf: PathBuf,
    ) -> Result<(), String> {
        let fault = args.broker_fault;
        let production = args.mode == Mode::ProductionBroker;
        trace.record("broker.fault.configured", fault.label());
        trace.record(
            "broker.pipes.begin",
            "opening inherited anonymous pipe handles",
        );
        let (mut broker_read, mut broker_write) = broker_pipes().inspect_err(|e| {
            trace.error("broker.pipes.failed", e);
        })?;
        trace.record(
            "broker.pipes.ok",
            "inherited pipes validated and inheritance cleared",
        );

        let stats = Arc::new(BrokerStats::default());
        let phase_a = Arc::new(PhaseA::default());
        let grouped_completed = Arc::new(AtomicBool::new(false));
        let observer = Arc::new(Observed::default());
        let semantic = Arc::new(SemanticSnapshotState::default());
        let marker = format!("{RENDER_MARKER}{}", args.nonce);
        let document_url = args.initial_url.clone().unwrap_or_else(|| {
            format!(
                "http://127.0.0.1:{}/document/broker/{}",
                args.fixture_port, args.nonce
            )
        });
        let mut context = tauri::generate_context!();
        context.config_mut().app.windows.clear();
        let result_flag = Arc::new(AtomicBool::new(false));
        let result_from_thread = result_flag.clone();
        // Pre-arm epoch 1 before CoreWebView2.Navigate: some runtime versions
        // dispatch WebResourceRequested before NavigationStarting. The first
        // controlled navigation stays on epoch 1 regardless of event order.
        let page_generation = Arc::new(AtomicU64::new(1));
        let network_admission = Arc::new(ProductionNetworkAdmission::default());
        // One private denied WebView2 popup intent per host owner. This is a
        // short-lived capability observation, never an independent ledger.
        let popup_slot = Arc::new(Mutex::new(PopupExpectation::default()));
        let root = args.root.clone();
        let pid = std::process::id();
        let port = args.fixture_port;
        let session = args.nonce.clone();
        let init_trace = trace.clone();
        let setup_stats = stats.clone();
        let setup_observer = observer.clone();

        trace.record(
            "broker.tauri.build.begin",
            "initializing brokered Tauri host",
        );
        let app = tauri::Builder::default()
            .setup(move |app| {
                let (tx, rx) = mpsc::sync_channel::<BrokerTicket>(BROKER_QUEUE_LIMIT);
                let worker_trace = init_trace.clone();
                let worker_stats = setup_stats.clone();
                let worker_session = session.clone();
                let worker_fault = fault;
                let worker_production = production;
                let worker_initial_url = document_url.clone();
                let worker_generation = page_generation.clone();
                let worker_network_admission = network_admission.clone();
                let worker_popup_slot = popup_slot.clone();
                let worker_phase_a = phase_a.clone();
                let worker_grouped_completed = grouped_completed.clone();
                let handle = app.handle().clone();
                thread::spawn(move || {
                    let mut parent_attested = false;
                    // False for every existing production/physical fixture.
                    // An attested parent must explicitly opt in during the
                    // first 204 readiness ACK before the host offers turns.
                    let mut worker_control_turns = false;
                    let mut next_control_turn_id = 0u64;
                    let mut last_observation_id = 0u64;
                    let mut last_check_sequence = 0u64;
                    let mut native_dom_identity = NativeDomIdentity::default();
                    let mut used_dom_approval_ids = HashSet::new();
                    loop {
                        if worker_production && parent_attested && !worker_control_turns {
                            // The authenticated parent's pending observation
                            // command takes precedence over a *new* resource
                            // ticket. Never read control bytes while awaiting
                            // a reply to an already forwarded GET.
                            match broker_control_available(&broker_read) {
                                Ok(true) => {
                                    if let Err(reason) = service_parent_dom_control(
                                        &mut broker_read,
                                        &mut broker_write,
                                        DomControlScope { app: &handle, session: &worker_session, popup_slot: &worker_popup_slot, network_admission: &worker_network_admission, page_generation: worker_generation.clone(), stats: worker_stats.clone(), initial_url: &worker_initial_url },
                                        &mut last_observation_id,
                                        &mut last_check_sequence,
                                        &mut native_dom_identity,
                                        &mut used_dom_approval_ids,
                                    ) {
                                        worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                        worker_stats.broken.store(true, Ordering::Release);
                                        worker_trace.error("production.observe.pipe.denied", reason);
                                        break;
                                    }
                                    worker_trace.record("production.observe.replied",
                                        "authenticated bounded DOM control terminal delivered to parent");
                                    continue;
                                }
                                Ok(false) => {}
                                Err(_) => {
                                    worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                    worker_stats.broken.store(true, Ordering::Release);
                                    worker_trace.error("production.observe.pipe.broken",
                                        "authenticated parent control pipe unavailable");
                                    break;
                                }
                            }
                        }
                        // Only the one worker that handles v1 resource frames
                        // may read the inbound parent pipe. During an active
                        // resource reply it consumes ONLY the exact v1 reply;
                        // v2 observation requests are processed while idle.
                        let ticket = if worker_production && parent_attested {
                            match rx.recv_timeout(if worker_control_turns {
                                PRODUCTION_CONTROL_TURN_POLL
                            } else {
                                Duration::from_millis(30)
                            }) {
                                Ok(ticket) => ticket,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    if worker_control_turns {
                                        if worker_stats.broken.load(Ordering::Acquire) {
                                            break;
                                        }
                                        if worker_stats.pending.load(Ordering::Acquire) != 0 {
                                            // A UI request is entering the
                                            // bounded queue; never offer a
                                            // control slot over its deferral.
                                            continue;
                                        }
                                        // No pending native COM deferral or
                                        // forwarded GET: the single host pipe
                                        // worker now freezes its ticket queue
                                        // until one authenticated choice and
                                        // optional one v2 control complete.
                                        let Some(id) = next_control_turn_id.checked_add(1) else {
                                            worker_stats.broken.store(true, Ordering::Release);
                                            break;
                                        };
                                        next_control_turn_id = id;
                                        if let Err(reason) = service_parent_control_turn(
                                            &mut broker_read,
                                            &mut broker_write,
                                            DomControlScope { app: &handle, session: &worker_session, popup_slot: &worker_popup_slot, network_admission: &worker_network_admission, page_generation: worker_generation.clone(), stats: worker_stats.clone(), initial_url: &worker_initial_url },
                                            id,
                                            DomControlState { last_observation_id: &mut last_observation_id, last_check_sequence: &mut last_check_sequence, identities: &mut native_dom_identity, used_approval_ids: &mut used_dom_approval_ids },
                                        ) {
                                            worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                            worker_stats.broken.store(true, Ordering::Release);
                                            worker_trace.error("production.control-turn.denied", reason);
                                            break;
                                        }
                                        continue;
                                    }
                                    match broker_control_available(&broker_read) {
                                        Ok(false) => continue,
                                        Ok(true) => {
                                            let result = service_parent_dom_control(
                                                &mut broker_read,
                                                &mut broker_write,
                                                DomControlScope { app: &handle, session: &worker_session, popup_slot: &worker_popup_slot, network_admission: &worker_network_admission, page_generation: worker_generation.clone(), stats: worker_stats.clone(), initial_url: &worker_initial_url },
                                                &mut last_observation_id,
                                                &mut last_check_sequence,
                                                &mut native_dom_identity,
                                                &mut used_dom_approval_ids,
                                            );
                                            if let Err(reason) = result {
                                                worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                                worker_stats.broken.store(true, Ordering::Release);
                                                worker_trace.error("production.observe.pipe.denied", reason);
                                                break;
                                            }
                                            worker_trace.record("production.observe.replied",
                                                "authenticated bounded DOM control terminal delivered to parent");
                                            continue;
                                        }
                                        Err(_) => {
                                            worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                            worker_stats.broken.store(true, Ordering::Release);
                                            worker_trace.error("production.observe.pipe.broken",
                                                "authenticated parent control pipe unavailable");
                                            break;
                                        }
                                    }
                                }
                            }
                        } else {
                            match rx.recv() {
                                Ok(ticket) => ticket,
                                Err(_) => break,
                            }
                        };
                        if let Some(ready) = ticket.production_ready {
                            // A successful first response is a parent policy
                            // attestation, never proof from the child itself.
                            // No WebView2 navigation may occur earlier.
                            let acknowledged = (|| -> Result<bool, String> {
                                if !worker_production || ticket.id != 0
                                    || ready.session != worker_session
                                    || ready.host_pid != pid || !production_broker_url(&worker_initial_url)
                                { return Err("unexpected production readiness request".into()) }
                                let body = serde_json::to_vec(&ready)
                                    .map_err(|_| "production readiness encoding failed")?;
                                broker_write_frame(&mut broker_write, &body)
                                    .map_err(|_| "production readiness pipe write failed")?;
                                let reply = broker_read_frame(&mut broker_read, BROKER_REPLY_DEADLINE)
                                    .map_err(|_| "production readiness parent authorization unavailable")?;
                                let response = broker_reply(&reply, &worker_session, 0)
                                    .map_err(|_| "production readiness reply identity invalid")?;
                                let control_turns = serde_json::from_slice::<BrokerReply>(&reply)
                                    .map_err(|_| "production control-turn readiness invalid")?
                                    .control_turns == Some(true);
                                if response.status != 204 || !response.body.is_empty()
                                    || response.synthetic || response.binding.is_some()
                                { return Err("production parent refused WebView2 readiness".into()) }
                                Ok(control_turns)
                            })();
                            worker_control_turns = match acknowledged {
                                Ok(enabled) => enabled,
                                Err(reason) => {
                                    worker_stats.broken.store(true, Ordering::Release);
                                    worker_trace.error("production.handshake.denied", &reason);
                                    break;
                                }
                            };
                            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                            let core_app = handle.clone();
                            let approved_url = worker_initial_url.clone();
                            let admission = worker_network_admission.clone();
                            let ack_trace = worker_trace.clone();
                            let dispatched = handle.run_on_main_thread(move || {
                                let navigation_ack = ack_tx.clone();
                                let result = core_app.get_webview_window("browser-host")
                                    .ok_or("production controller vanished")
                                    .and_then(|window| window.with_webview(move |native| {
                                        let success = unsafe { native.controller().CoreWebView2() }
                                            .and_then(|core| {
                                                admission.armed.store(true, Ordering::Release);
                                                unsafe { core.Navigate(&HSTRING::from(approved_url)) }
                                            })
                                            .is_ok();
                                        let _ = navigation_ack.send(success);
                                    }).map_err(|_| "production controller dispatch failed"));
                                if result.is_ok() {
                                    ack_trace.record("production.navigation.started", "parent-authorized HTTPS initial navigation dispatched");
                                } else {
                                    ack_trace.error("production.navigation.denied", "native parent-authorized navigation could not dispatch");
                                }
                                if result.is_err() {
                                    let _ = ack_tx.send(false);
                                }
                            });
                            if dispatched.is_err() || ack_rx.recv_timeout(Duration::from_secs(3)) != Ok(true) {
                                worker_stats.broken.store(true, Ordering::Release);
                                worker_trace.error("production.navigation.failed", "native UI acknowledgement absent");
                                break;
                            }
                            worker_trace.record("production.handshake.accepted", "independent parent attested original process and effective UDF");
                            parent_attested = true;
                            continue;
                        }
                        if worker_stats.broken.load(Ordering::Acquire) {
                            let trace = worker_trace.clone();
                            let stats = worker_stats.clone();
                            let generation = worker_generation.clone();
                            let phase = worker_phase_a.clone();
                            if handle.run_on_main_thread(move || {
                                broker_drain_on_ui(ticket.id, BrokerPayload::denied(502), &trace, &stats, &generation, &phase);
                            }).is_err() {
                                worker_trace.error("broker.ui.dispatch.failed", "cannot drain after session invalidation");
                                worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                            }
                            break;
                        }
                        let attested_successor = if ticket.native_successor {
                            worker_network_admission.attested_successor_action(
                                &ticket.url, ticket.page_generation, Duration::from_secs(2),
                            )
                        } else {
                            None
                        };
                        if ticket.native_successor && attested_successor.is_none() {
                            worker_trace.record(
                                "production.successor.navigation-unattested",
                                "successor denied without matching native NavigationStarting",
                            );
                            let trace = worker_trace.clone();
                            let stats = worker_stats.clone();
                            let generation = worker_generation.clone();
                            let phase = worker_phase_a.clone();
                            if handle.run_on_main_thread(move || {
                                broker_drain_on_ui(
                                    ticket.id,
                                    BrokerPayload::denied(403),
                                    &trace,
                                    &stats,
                                    &generation,
                                    &phase,
                                );
                            }).is_err() {
                                worker_stats.broken.store(true, Ordering::Release);
                                break;
                            }
                            continue;
                        }
                        let wire = BrokerRequest {
                            version: 1,
                            session: &worker_session,
                            request_id: ticket.id,
                            method: "GET",
                            url: &ticket.url,
                            resource_class: ticket.resource_class,
                            page_generation: worker_production.then_some(ticket.page_generation),
                            causal_native_action_id: attested_successor.as_deref(),
                        };
                        let mut finished_early = false;
                        let answer = (|| -> io::Result<BrokerPayload> {
                            if ticket.session != worker_session
                                || ticket.page_generation == 0
                                || ticket.page_generation > worker_generation.load(Ordering::Acquire)
                            {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "broker request native session or page identity invalid",
                                ));
                            }
                            let body = serde_json::to_vec(&wire)
                                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "broker request serialization failed"))?;
                            broker_write_frame(&mut broker_write, &body)?;
                            if worker_fault == BrokerFault::CancelPending && ticket.id == 1 {
                                // A real parent GET is already in flight. Cancel its
                                // native COM deferral *before reading* any parent
                                // reply, with UI-thread acknowledgment rather than
                                // a timing-dependent sleep.
                                let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                                let trace = worker_trace.clone();
                                let stats = worker_stats.clone();
                                let phase = worker_phase_a.clone();
                                let generation = worker_generation.clone();
                                handle.run_on_main_thread(move || {
                                    phase.event("pending-cancel-before-reply", stats.pending.load(Ordering::Acquire));
                                    stats.fault_triggered.store(true, Ordering::Release);
                                    stats.broken.store(true, Ordering::Release);
                                    stats.cancelled.fetch_add(1, Ordering::Relaxed);
                                    phase.cancelled_pending.fetch_add(1, Ordering::Relaxed);
                                    broker_drain_all_on_ui(503, &trace, &stats, &generation, &phase);
                                    let _ = ack_tx.send(());
                                }).map_err(|_| io::Error::other("native pending cancellation dispatch failed"))?;
                                if ack_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                                    // The UI apartment is not servicing COM
                                    // deferrals. Never continue the browser.
                                    worker_trace.error("broker.phase-a.cancel.ack.failed", "COM cancellation acknowledgment unavailable");
                                    std::process::exit(1);
                                }
                                finished_early = true;
                                // Consume at most one buffered reply solely to
                                // prove it is not installed/replayed after cancel.
                                if let Ok(frame) = broker_read_frame(&mut broker_read, BROKER_FAULT_DEADLINE) {
                                    if broker_reply(&frame, &worker_session, ticket.id).is_ok() {
                                        worker_phase_a.suppressed_late.fetch_add(1, Ordering::Relaxed);
                                        worker_phase_a.note("late-parent-reply-discarded");
                                    } else {
                                        worker_phase_a.note("late-parent-reply-invalid");
                                    }
                                } else {
                                    worker_phase_a.note("late-parent-reply-not-observed");
                                }
                                return Err(io::Error::new(io::ErrorKind::Interrupted, "pending cancellation completed locally"));
                            }
                            let frame = broker_read_frame(&mut broker_read, worker_fault.reply_deadline())?;
                            // The stale-session seam validates the *actual* parent
                            // reply against a deliberately different session.
                            // No altered request or secret is transmitted.
                            let expected_session = if worker_fault == BrokerFault::StaleSession {
                                format!("x{worker_session}")
                            } else {
                                worker_session.clone()
                            };
                            let mut payload = broker_reply(&frame, &expected_session, ticket.id)
                                .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))?;
                            if worker_fault == BrokerFault::DuplicateParent && ticket.id == 1 {
                                // The runner must send two same-session/id v1
                                // frames without a second GET. The second is a
                                // true unsolicited parent replay, never applied.
                                let replay = broker_read_frame(&mut broker_read, BROKER_FAULT_DEADLINE)?;
                                if broker_reply(&replay, &worker_session, ticket.id).is_ok() {
                                    worker_phase_a.event("duplicate-parent-frame-rejected", worker_stats.pending.load(Ordering::Acquire));
                                    worker_phase_a.duplicate_parent_rejected.fetch_add(1, Ordering::Relaxed);
                                    worker_phase_a.suppressed_late.fetch_add(1, Ordering::Relaxed);
                                } else {
                                    worker_phase_a.note("stale-parent-frame-rejected");
                                    worker_phase_a.event("stale-parent-frame-rejected", worker_stats.pending.load(Ordering::Acquire));
                                    worker_phase_a.duplicate_parent_rejected.fetch_add(1, Ordering::Relaxed);
                                }
                                return Err(io::Error::new(io::ErrorKind::InvalidData, "unsolicited parent broker reply rejected"));
                            }
                            payload.binding = Some(BrokerBinding {
                                request_id: ticket.id,
                                session: worker_session.clone(),
                                url: ticket.url.clone(),
                                page_generation: ticket.page_generation,
                            });
                            Ok(payload)
                        })();
                        if finished_early {
                            break;
                        }
                        let failure = answer.is_err();
                        let distinct_broker_eof = worker_fault == BrokerFault::BrokerProcessKill
                            && ticket.id == 2
                            && answer.as_ref().err().is_some_and(distinct_broker_writer_eof);
                        let response = match answer {
                            Ok(payload) => payload,
                            Err(error) => {
                                worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                worker_stats.broken.store(true, Ordering::Release);
                                if error.kind() == io::ErrorKind::TimedOut {
                                    worker_stats.timeouts.fetch_add(1, Ordering::Relaxed);
                                    if worker_fault == BrokerFault::DependentTimeout && ticket.id == 2 {
                                        worker_phase_a.note("dependent-reply-deadline-expired");
                                        worker_trace.record("broker.phase-a.dependent-timeout.expired", "dependent Fetch broker reply missing at bounded native deadline");
                                    }
                                }
                                if worker_fault != BrokerFault::None {
                                    worker_stats.fault_triggered.store(true, Ordering::Release);
                                }
                                worker_trace.error("broker.pipe.failed", &io_error(&error));
                                BrokerPayload::denied(if error.kind() == io::ErrorKind::TimedOut { 504 } else { 502 })
                            }
                        };
                        let reply_trace = worker_trace.clone();
                        let reply_stats = worker_stats.clone();
                        let reply_generation = worker_generation.clone();
                        let reply_phase_a = worker_phase_a.clone();
                        let reply_grouped_completed = worker_grouped_completed.clone();
                        let reply_app = handle.clone();
                        let reply_fault = worker_fault;
                        let reply_old_epoch = ticket.page_generation;
                        let duplicate_late = worker_fault == BrokerFault::DuplicateLate && ticket.id == 1;
                        let com_completion = worker_production
                            .then(|| mpsc::sync_channel::<Option<u16>>(1));
                        let com_sender = com_completion.as_ref().map(|(sender, _)| sender.clone());
                        if let Err(error) = handle.run_on_main_thread(move || {
                            if failure {
                                if reply_fault == BrokerFault::BrokerProcessKill && ticket.id == 2
                                    && distinct_broker_eof
                                {
                                    // The separately owned parent has proved
                                    // ORIGINAL helper OS-HANDLE kill/job/exit.
                                    // Here we prove only the real closed pipe
                                    // AND actual UI COM synthetic502 terminal.
                                    let status = broker_finish_on_ui(
                                        ticket.id, response, &reply_trace,
                                        &reply_stats, &reply_generation, &reply_phase_a,
                                    );
                                    if status == Some(502)
                                        && reply_stats.pending.load(Ordering::Acquire) == 0
                                        && reply_phase_a.triggered.load(Ordering::Acquire)
                                    {
                                        reply_phase_a.note(reply_fault.dependent_terminal_event());
                                        reply_trace.record(reply_fault.dependent_terminal_stage(),
                                            "original broker writer EOF; exact dependent native COM SetResponse and Complete 502");
                                        reply_grouped_completed.store(true, Ordering::Release);
                                    } else {
                                        reply_trace.error("broker.phase-a.broker-process-kill.com-unverified",
                                            "real helper EOF did not complete exact native 502 deferral");
                                        broker_drain_all_on_ui(
                                            502, &reply_trace, &reply_stats,
                                            &reply_generation, &reply_phase_a);
                                    }
                                } else {
                                    broker_drain_on_ui(
                                        ticket.id, response, &reply_trace, &reply_stats,
                                        &reply_generation, &reply_phase_a);
                                }
                            } else {
                                let installed_status = broker_finish_on_ui(
                                    ticket.id, response, &reply_trace, &reply_stats, &reply_generation, &reply_phase_a,
                                );
                                if reply_fault.grouped_stale() && ticket.id == 2 {
                                    finish_grouped_stale_on_ui(
                                        &reply_app, reply_fault, reply_old_epoch, installed_status,
                                        GroupedFixtureCompletion { page_generation: reply_generation.clone(), phase: reply_phase_a.clone(), stats: reply_stats.clone(), trace: reply_trace.clone(), completed: reply_grouped_completed.clone() },
                                    );
                                }
                                if let Some(sender) = com_sender {
                                    // A real native UI completion is the only
                                    // authority to unlock the parent receipt.
                                    let _ = sender.send(installed_status);
                                }
                                if duplicate_late {
                                    reply_phase_a.event("duplicate-completion-replayed", reply_stats.pending.load(Ordering::Acquire));
                                    reply_stats.fault_triggered.store(true, Ordering::Release);
                                    // Invoke the genuine native completion path a
                                    // second time for the exact same requestId.
                                    // The completed COM request is no longer in
                                    // BROKER_PENDING: no second SetResponse.
                                    broker_finish_on_ui(
                                        ticket.id, BrokerPayload::denied(502),
                                        &reply_trace, &reply_stats, &reply_generation, &reply_phase_a,
                                    );
                                    reply_phase_a.duplicate_completion_suppressed.fetch_add(1, Ordering::Relaxed);
                                    reply_stats.broken.store(true, Ordering::Release);
                                }
                            }
                        }) {
                            worker_trace.error("broker.ui.dispatch.failed", &error.to_string());
                            worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                            worker_stats.broken.store(true, Ordering::Release);
                            break;
                        }
                        if let Some((_, receiver)) = com_completion {
                            // The parent must not report a delivered response
                            // just because it successfully wrote a pipe frame.
                            // There is one COM completion and one ACK per
                            // exact production request, after native success.
                            let acknowledged = receiver.recv_timeout(Duration::from_secs(3))
                                .ok()
                                .flatten()
                                .filter(|_| {
                                    !worker_stats.broken.load(Ordering::Acquire)
                                        && ticket.page_generation != 0
                                        && ticket.page_generation ==
                                            worker_generation.load(Ordering::Acquire)
                                });
                            let Some(status) = acknowledged else {
                                worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                worker_stats.broken.store(true, Ordering::Release);
                                worker_trace.error("production.com-ack.denied",
                                    "bound native SetResponse/Complete acknowledgment absent");
                                break;
                            };
                            let ack = BrokerComCompletion {
                                version: 1,
                                session: &worker_session,
                                request_id: ticket.id,
                                kind: "com-completed",
                                status,
                                page_generation: ticket.page_generation,
                            };
                            let write = serde_json::to_vec(&ack)
                                .map_err(|_| io::Error::other("native completion ACK encoding"))
                                .and_then(|body| broker_write_frame(&mut broker_write, &body));
                            if write.is_err() {
                                worker_stats.errors.fetch_add(1, Ordering::Relaxed);
                                worker_stats.broken.store(true, Ordering::Release);
                                worker_trace.error("production.com-ack.pipe.failed",
                                    "native completion ACK cannot reach parent");
                                break;
                            }
                            worker_trace.record("production.com-ack.sent",
                                "exact parent request completed by WebView2 COM deferral");
                        }
                        if failure {
                            // Do not service new requests over a compromised or
                            // stalled reply channel. Future intercepted requests
                            // receive local 502 with no direct-network fallback.
                            break;
                        }
                    }
                });
                init_trace.record("broker.worker.ready", "bounded pipe request worker started");

                let title_trace = init_trace.clone();
                let title_observer = setup_observer.clone();
                let title_stats = setup_stats.clone();
                let expected_title = marker.clone();
                let title_semantic = semantic.clone();
                let title_generation = page_generation.clone();
                let title_expected_url = document_url.clone();
                let title_session = session.clone();
                let webview = WebviewWindowBuilder::new(
                    app,
                    "browser-host",
                    WebviewUrl::External("about:blank".parse().map_err(std::io::Error::other)?),
                )
                .visible(false)
                .drag_and_drop(false)
                .data_directory(udf.clone())
                .on_document_title_changed(move |webview, title| {
                    if title == expected_title && !title_stats.broken.load(Ordering::Acquire) {
                        title_observer.scripted.store(true, Ordering::Release);
                        title_trace.record("broker.dom.marker", "native document title marker observed");
                        if fault == BrokerFault::RendererCrashPending {
                            // Renderer-crash acceptance cannot operate on an
                            // unrendered first-document deferral. The parent
                            // first delivers one controlled HTML document;
                            // this native callback attests its actual JS title
                            // and only NOW starts a single controlled pending
                            // dependent GET, so the subsequent Page.crash is
                            // an actual renderer/process failure experiment.
                            if title_semantic.requested.swap(true, Ordering::AcqRel) {
                                return;
                            }
                            let expected_url = title_expected_url.clone();
                            let trace = title_trace.clone();
                            let script = format!(
                                "fetch('/fetch/broker/{}').catch(()=>{{}});",
                                title_session
                            );
                            if webview.with_webview(move |native| {
                                let core = match unsafe { native.controller().CoreWebView2() } {
                                    Ok(core) => core,
                                    Err(_) => {
                                        trace.error("broker.phase-a.renderer-core.failed", "native controller unavailable");
                                        return;
                                    }
                                };
                                let mut raw = PWSTR::null();
                                if unsafe { core.Source(&mut raw) }.is_err()
                                    || take_pwstr(raw) != expected_url
                                {
                                    trace.error("broker.phase-a.renderer-page.stale", "actual rendered page source mismatch");
                                    return;
                                }
                                let completion_trace = trace.clone();
                                let completed = ExecuteScriptCompletedHandler::create(Box::new(
                                    move |result, _| {
                                        if result.is_err() {
                                            completion_trace.error("broker.phase-a.renderer-fetch.failed", "controlled native script rejected");
                                        }
                                        Ok(())
                                    },
                                ));
                                if unsafe {
                                    core.ExecuteScript(&HSTRING::from(script), &completed)
                                }.is_err() {
                                    trace.error("broker.phase-a.renderer-fetch.dispatch-failed", "controlled dependent fetch not dispatched");
                                } else {
                                    trace.record("broker.phase-a.renderer-fetch.dispatched", "fixed native dependent fetch after actual renderer marker");
                                }
                            }).is_err() {
                                title_trace.error("broker.phase-a.renderer-ui.failed", "native UI callback unavailable");
                            }
                            return;
                        }
                        // The existing external fixture script set the title.
                        // Probe that real renderer once, with a fixed script;
                        // never execute model-supplied JavaScript or selectors.
                        if fault != BrokerFault::None
                            || title_semantic.requested.swap(true, Ordering::AcqRel)
                        {
                            return;
                        }
                        let expected_url = title_expected_url.clone();
                        let title = expected_title.clone();
                        let state = title_semantic.clone();
                        let stats = title_stats.clone();
                        let generation = title_generation.clone();
                        let trace = title_trace.clone();
                        let epoch = generation.load(Ordering::Acquire);
                        let dispatched = webview.with_webview(move |native| {
                            let core = match unsafe { native.controller().CoreWebView2() } {
                                Ok(core) => core,
                                Err(_) => {
                                    trace.error("semantic.snapshot.core.failed", "native controller unavailable");
                                    state.fail("snapshot-native-controller-unavailable");
                                    return;
                                }
                            };
                            let mut source = PWSTR::null();
                            if unsafe { core.Source(&mut source) }.is_err() {
                                state.fail("snapshot-native-source-unavailable");
                                return;
                            }
                            if take_pwstr(source) != expected_url
                                || stats.broken.load(Ordering::Acquire)
                                || epoch != generation.load(Ordering::Acquire)
                            {
                                state.fail("snapshot-native-page-stale");
                                return;
                            }
                            let callback_core = core.clone();
                            let callback_state = state.clone();
                            let callback_stats = stats.clone();
                            let callback_generation = generation.clone();
                            let callback_trace = trace.clone();
                            let callback_url = expected_url.clone();
                            let callback_title = title.clone();
                            let completed = ExecuteScriptCompletedHandler::create(Box::new(
                                move |hr, output| {
                                    if hr.is_err() {
                                        callback_state.fail("snapshot-native-script-failed");
                                        callback_trace.error("semantic.snapshot.script.failed", "WebView2 script completion failed");
                                        return Ok(());
                                    }
                                    let mut current_source = PWSTR::null();
                                    if unsafe { callback_core.Source(&mut current_source) }.is_err() {
                                        callback_state.fail("snapshot-native-source-unavailable");
                                        return Ok(());
                                    }
                                    if take_pwstr(current_source) != callback_url
                                        || callback_stats.broken.load(Ordering::Acquire)
                                    {
                                        callback_state.fail("snapshot-native-page-stale");
                                        return Ok(());
                                    }
                                    match verify_semantic_snapshot(
                                        &output,
                                        &callback_url,
                                        &callback_title,
                                        epoch,
                                        callback_generation.load(Ordering::Acquire),
                                    ) {
                                        Ok(proof) => {
                                            callback_trace.record("semantic.snapshot.verified", "bounded native-validated real DOM summary");
                                            callback_state.succeed(proof);
                                        }
                                        Err(reason) => {
                                            callback_trace.error("semantic.snapshot.rejected", reason);
                                            callback_state.fail(reason);
                                        }
                                    }
                                    Ok(())
                                },
                            ));
                            if unsafe {
                                core.ExecuteScript(&HSTRING::from(SEMANTIC_SNAPSHOT_JS), &completed)
                            }
                            .is_err()
                            {
                                state.fail("snapshot-native-dispatch-failed");
                                trace.error("semantic.snapshot.dispatch.failed", "WebView2 ExecuteScript rejected");
                            } else {
                                trace.record("semantic.snapshot.dispatched", "fixed bounded DOM script dispatched");
                            }
                        });
                        if dispatched.is_err() {
                            title_semantic.fail("snapshot-native-ui-dispatch-failed");
                            title_trace.error("semantic.snapshot.ui.failed", "native WebView2 dispatch failed");
                        }
                    }
                })
                .build()
                .inspect_err(|e| {
                    init_trace.error("broker.webview.create.failed", &error_chain(e));
                })?;
                init_trace.record("broker.webview.created", "hidden WebView2 shell initialized");

                let callback_trace = init_trace.clone();
                let callback_stats = setup_stats.clone();
                let callback_url = document_url.clone();
                let callback_session = session.clone();
                let callback_session_for_ready = callback_session.clone();
                let callback_port = port;
                let callback_tx = tx;
                let callback_ready_tx = callback_tx.clone();
                let callback_production = production;
                let callback_udf = udf.clone();
                let callback_fault = fault;
                let callback_generation = page_generation.clone();
                let callback_network_admission = network_admission.clone();
                let callback_popup_slot = popup_slot.clone();
                let callback_phase_a = phase_a.clone();
                let callback_observer = setup_observer.clone();
                let counter = Arc::new(AtomicU64::new(0));
                webview.with_webview(move |native| {
                    if callback_fault == BrokerFault::MissingIntercept {
                        // Deterministic configuration-denial seam, NOT proof that
                        // an actual missed hook blocked a network request.
                        // Never navigate with interception deliberately absent.
                        callback_stats.fault_triggered.store(true, Ordering::Release);
                        callback_stats.broken.store(true, Ordering::Release);
                        callback_trace.record("broker.fault.no_intercept", "hook omitted and navigation suppressed");
                        return;
                    }
                    let installed = (|| -> windows::core::Result<()> {
                        let environment = native.environment();
                        let controller = native.controller();
                        let core = unsafe { controller.CoreWebView2()? };
                        if callback_production {
                            // Before a classified/approved action authority
                            // exists, untrusted remote JavaScript MUST NOT run:
                            // GET handlers, beacons and credential/event effects
                            // could otherwise mutate a site without a tool
                            // approval. This is a read-only production bridge;
                            // do not secretly enable interactive model tools.
                            let settings = unsafe { core.Settings()? };
                            unsafe {
                                settings.SetIsScriptEnabled(false)?;
                                settings.SetIsWebMessageEnabled(false)?;
                                settings.SetAreDefaultScriptDialogsEnabled(false)?;
                                settings.SetAreHostObjectsAllowed(false)?;
                            }
                            // No WebView-created page, native download, site
                            // permission or unrestricted system picker may
                            // escape the single Clack-owned page. Later popup
                            // and download capabilities must use central TF2/
                            // TF3 approvals and bounded page identities.
                            let popup_stats = callback_stats.clone();
                            let popup_trace = callback_trace.clone();
                            let popup_core = core.clone();
                            let popup_url = callback_url.clone();
                            let popup_session = callback_session.clone();
                            let popup_generation = callback_generation.clone();
                            let popup_slot = callback_popup_slot.clone();
                            let new_window = NewWindowRequestedEventHandler::create(Box::new(
                                move |_, args| {
                                    let Some(args) = args else {
                                        production_fatal_feature_veto(
                                            &popup_trace, &popup_stats, "production.popup.args-missing");
                                    };
                                    if unsafe { args.SetHandled(true) }.is_err() {
                                        production_fatal_feature_veto(
                                            &popup_trace, &popup_stats, "production.popup.veto-failed");
                                    }
                                    let mut requested = PWSTR::null();
                                    let mut current = PWSTR::null();
                                    let admitted = unsafe { args.Uri(&mut requested) }.is_ok()
                                        && unsafe { popup_core.Source(&mut current) }.is_ok()
                                        && register_blocked_popup(
                                            &popup_slot, &popup_session,
                                            &take_pwstr(current), &popup_url,
                                            &take_pwstr(requested),
                                            popup_generation.load(Ordering::Acquire),
                                        );
                                    if admitted {
                                        popup_trace.record("production.popup.intent-captured",
                                            "new-window vetoed; one original-page intent available to authenticated parent only");
                                    } else {
                                        popup_trace.record("production.popup.intent-denied",
                                            "new-window vetoed without a reusable destination capability");
                                    }
                                    Ok(())
                                },
                            ));
                            let mut popup_token = 0;
                            unsafe { core.add_NewWindowRequested(&new_window, &mut popup_token)?; }
                            let core4: ICoreWebView2_4 = core.cast()?;
                            let download_stats = callback_stats.clone();
                            let download_trace = callback_trace.clone();
                            let download = DownloadStartingEventHandler::create(Box::new(
                                move |_, args| {
                                    let Some(args) = args else {
                                        production_fatal_feature_veto(
                                            &download_trace, &download_stats, "production.download.args-missing");
                                    };
                                    if unsafe { args.SetCancel(true) }.is_err() {
                                        production_fatal_feature_veto(
                                            &download_trace, &download_stats, "production.download.veto-failed");
                                    }
                                    Ok(())
                                },
                            ));
                            let mut download_token = 0;
                            unsafe { core4.add_DownloadStarting(&download, &mut download_token)?; }
                            let permission_stats = callback_stats.clone();
                            let permission_trace = callback_trace.clone();
                            let permission = PermissionRequestedEventHandler::create(Box::new(
                                move |_, args| {
                                    let Some(args) = args else {
                                        production_fatal_feature_veto(
                                            &permission_trace, &permission_stats, "production.permission.args-missing");
                                    };
                                    if unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) }
                                        .is_err() {
                                        production_fatal_feature_veto(
                                            &permission_trace, &permission_stats, "production.permission.veto-failed");
                                    }
                                    Ok(())
                                },
                            ));
                            let mut permission_token = 0;
                            unsafe { core.add_PermissionRequested(&permission, &mut permission_token)?; }
                            callback_trace.record("production.untrusted-features.denied", "remote scripts, popups, downloads, permissions and web messages disabled pending native authority");
                        }
                        // The _22 API is required. Its ALL source kinds include
                        // document, iframe, worker, and shared-worker requests.
                        // Never silently downgrade to a filter omitting sources.
                        let core22: ICoreWebView2_22 = core.cast()?;
                        // Native events, never window polling or a debug port,
                        // prove that a renderer/browser actually failed. Any
                        // outstanding COM deferrals are revoked on the same UI
                        // apartment. If the crashed COM interface will not
                        // accept a synthetic response, broker_finish_on_ui
                        // terminates the host rather than allow fallback.
                        let failed_stats = callback_stats.clone();
                        let failed_phase = callback_phase_a.clone();
                        let failed_trace = callback_trace.clone();
                        let failed_generation = callback_generation.clone();
                        let process_failed = ProcessFailedEventHandler::create(Box::new(
                            move |_, args| {
                                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(0);
                                if let Some(args) = args {
                                    let _ = unsafe { args.ProcessFailedKind(&mut kind) };
                                }
                                failed_phase.process_failed.fetch_add(1, Ordering::Relaxed);
                                failed_phase.note("native-process-failed");
                                failed_trace.record("broker.phase-a.process-failed", "WebView2 native process failed event");
                                if failed_stats.pending.load(Ordering::Acquire) != 0 {
                                    failed_phase.event("process-failure-with-pending-deferrals", failed_stats.pending.load(Ordering::Acquire));
                                    failed_stats.fault_triggered.store(true, Ordering::Release);
                                    failed_stats.broken.store(true, Ordering::Release);
                                    failed_generation.fetch_add(1, Ordering::AcqRel);
                                    broker_drain_all_on_ui(502, &failed_trace, &failed_stats, &failed_generation, &failed_phase);
                                } else {
                                    failed_stats.broken.store(true, Ordering::Release);
                                }
                                Ok(())
                            }
                        ));
                        let mut failed_token = 0;
                        unsafe { core.add_ProcessFailed(&process_failed, &mut failed_token)?; }
                        if let Ok(env5) = environment.cast::<ICoreWebView2Environment5>() {
                            let exit_stats = callback_stats.clone();
                            let exit_phase = callback_phase_a.clone();
                            let exit_trace = callback_trace.clone();
                            let exit_generation = callback_generation.clone();
                            let browser_exited = BrowserProcessExitedEventHandler::create(Box::new(
                                move |_, _| {
                                    exit_phase.browser_exited.fetch_add(1, Ordering::Relaxed);
                                    exit_phase.note("native-browser-process-exited");
                                    exit_trace.record("broker.phase-a.browser-exited", "WebView2 browser process exited event");
                                    if exit_stats.pending.load(Ordering::Acquire) != 0 {
                                        exit_phase.event("browser-exit-with-pending-deferrals", exit_stats.pending.load(Ordering::Acquire));
                                        exit_stats.fault_triggered.store(true, Ordering::Release);
                                        exit_stats.broken.store(true, Ordering::Release);
                                        exit_generation.fetch_add(1, Ordering::AcqRel);
                                        broker_drain_all_on_ui(502, &exit_trace, &exit_stats, &exit_generation, &exit_phase);
                                    }
                                    Ok(())
                                }
                            ));
                            let mut browser_exit_token = 0;
                            unsafe { env5.add_BrowserProcessExited(&browser_exited, &mut browser_exit_token)?; }
                            callback_trace.record("broker.phase-a.browser-exit-hook", "WebView2 environment browser exit hook registered");
                        } else {
                            callback_phase_a.note("browser-exit-hook-unavailable");
                        }
                        let nav_generation = callback_generation.clone();
                        let nav_trace = callback_trace.clone();
                        let nav_stats = callback_stats.clone();
                        let nav_phase_a = callback_phase_a.clone();
                        let nav_fault = callback_fault;
                        let nav_production = callback_production;
                        let nav_expected_url = callback_url.clone();
                        let nav_admission = callback_network_admission.clone();
                        let nav_first_expected = Arc::new(AtomicBool::new(false));
                        let navigation_handler = NavigationStartingEventHandler::create(Box::new(
                            move |_, args| {
                                let Some(args) = args else {
                                    if nav_production {
                                        production_fatal_feature_veto(
                                            &nav_trace, &nav_stats, "production.navigation.args-missing");
                                    }
                                    nav_stats.errors.fetch_add(1, Ordering::Relaxed);
                                    nav_stats.broken.store(true, Ordering::Release);
                                    nav_trace.error("broker.navigation.unavailable", "native navigation args absent");
                                    return Ok(());
                                };
                                let mut raw = PWSTR::null();
                                if unsafe { args.Uri(&mut raw) }.is_err() {
                                    if nav_production {
                                        production_fatal_feature_veto(
                                            &nav_trace, &nav_stats, "production.navigation.uri-failed");
                                    }
                                    nav_stats.errors.fetch_add(1, Ordering::Relaxed);
                                    nav_stats.broken.store(true, Ordering::Release);
                                    nav_trace.error("broker.navigation.uri.failed", "native navigation URI unavailable");
                                    unsafe { args.SetCancel(true)?; }
                                    return Ok(());
                                }
                                let current_url = take_pwstr(raw);
                                if current_url == "about:blank"
                                    && !nav_first_expected.load(Ordering::Acquire)
                                    && (!nav_production || !nav_admission.armed.load(Ordering::Acquire))
                                {
                                    return Ok(());
                                }
                                if nav_fault.grouped_stale() && current_url == "about:blank"
                                    && nav_phase_a.grouped_navigation_requested.load(Ordering::Acquire)
                                    && nav_stats.pending.load(Ordering::Acquire) == 1
                                {
                                    // The parent holds the original dependent
                                    // HTTP response until it observes this
                                    // marker. Emit it ONLY inside a real native
                                    // NavigationStarting callback for the
                                    // single explicitly requested networkless
                                    // successor, not from a guessed clock or
                                    // synthetic AtomicU64-only invalidation.
                                    if nav_phase_a.grouped_navigation_observed.swap(true, Ordering::AcqRel) {
                                        unsafe { args.SetCancel(true)?; }
                                        return Ok(());
                                    }
                                    nav_generation.fetch_add(1, Ordering::AcqRel);
                                    let stage = match nav_fault {
                                        BrokerFault::NavigationStale =>
                                            "broker.phase-a.navigation-stale.invalidated",
                                        BrokerFault::SnapshotStale =>
                                            "broker.phase-a.snapshot-stale.invalidated",
                                        BrokerFault::ElementStale =>
                                            "broker.phase-a.element-stale.invalidated",
                                        _ => unreachable!(),
                                    };
                                    nav_phase_a.note("native-networkless-successor-navigation-observed");
                                    nav_trace.record(stage,
                                        "native WebView2 successor NavigationStarting invalidated old page generation");
                                    return Ok(());
                                }
                                if nav_production {
                                    if !nav_admission.navigation(&current_url, &nav_expected_url) {
                                        nav_trace.record("production.navigation.denied",
                                            "document outside one-use parent initial navigation authority");
                                        if unsafe { args.SetCancel(true) }.is_err() {
                                            production_fatal_feature_veto(
                                                &nav_trace, &nav_stats, "production.navigation.veto-failed");
                                        }
                                        return Ok(());
                                    }
                                    if current_url != nav_expected_url {
                                        // This is a separately, centrally
                                        // approved exact successor, not a
                                        // second initial document. In either
                                        // possible native event ordering its
                                        // generation must become precisely 2.
                                        match nav_generation.compare_exchange(
                                            1, 2, Ordering::AcqRel, Ordering::Acquire,
                                        ) {
                                            Ok(_) | Err(2) => {}
                                            _ => {
                                                production_fatal_feature_veto(
                                                    &nav_trace, &nav_stats,
                                                    "production.successor-generation-denied",
                                                );
                                            }
                                        }
                                    }
                                    nav_first_expected.store(true, Ordering::Release);
                                    nav_trace.record("production.navigation.policy-pending", "one-use exact native document epoch bound to TF3 resource authorization");
                                    return Ok(());
                                }
                                if nav_fault == BrokerFault::PageRace
                                    && nav_phase_a.triggered.load(Ordering::Acquire)
                                    && current_url == "about:blank"
                                {
                                    nav_generation.fetch_add(1, Ordering::AcqRel);
                                    nav_phase_a.note("native-about-blank-navigation-cancelled");
                                    nav_trace.record("broker.phase-a.navigation-cancelled", "controlled networkless navigation rejected");
                                    unsafe { args.SetCancel(true)?; }
                                    return Ok(());
                                }
                                let epoch = if current_url == nav_expected_url
                                    && !nav_first_expected.swap(true, Ordering::AcqRel)
                                {
                                    nav_generation.load(Ordering::Acquire)
                                } else {
                                    nav_generation.fetch_add(1, Ordering::AcqRel) + 1
                                };
                                if current_url != nav_expected_url {
                                    nav_stats.errors.fetch_add(1, Ordering::Relaxed);
                                    nav_stats.broken.store(true, Ordering::Release);
                                    nav_trace.error("broker.navigation.cancelled", "unexpected top-level navigation denied");
                                    unsafe { args.SetCancel(true)?; }
                                } else {
                                    nav_trace.record("broker.navigation.allowed", &format!("pageGeneration {epoch}"));
                                }
                                Ok(())
                            },
                        ));
                        let mut nav_token = 0;
                        unsafe { core.add_NavigationStarting(&navigation_handler, &mut nav_token)?; }
                        for scheme in ["http://*", "https://*"] {
                            unsafe {
                                core22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                                    &HSTRING::from(scheme),
                                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                                    COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
                                )?;
                            }
                        }
                        let event_env = environment.clone();
                        let event_stats = callback_stats.clone();
                        let event_trace = callback_trace.clone();
                        let event_counter = counter.clone();
                        let event_generation = callback_generation.clone();
                        let event_phase_a = callback_phase_a.clone();
                        let event_observer = callback_observer.clone();
                        let event_core = core.clone();
                        let event_document_url = callback_url.clone();
                        let event_production = callback_production;
                        let event_admission = callback_network_admission.clone();
                        let held_dependent = Arc::new(AtomicU64::new(0));
                        let event_held_dependent = held_dependent.clone();
                        let handler = WebResourceRequestedEventHandler::create(Box::new(
                            move |_, args| {
                                let Some(args) = args else {
                                    if event_production {
                                        production_fatal_feature_veto(
                                            &event_trace, &event_stats, "production.resource.args-missing");
                                    }
                                    return Ok(());
                                };
                                event_stats.intercepted.fetch_add(1, Ordering::Relaxed);
                                event_trace.record("broker.request.intercepted", &format!("pageGeneration {}", event_generation.load(Ordering::Acquire)));
                                let request = match unsafe { args.Request() } {
                                    Ok(request) => request,
                                    Err(_) => {
                                        return broker_deny_on_ui(&args, &event_env, 502, &event_trace, &event_stats);
                                    }
                                };
                                let mut uri = PWSTR::null();
                                let mut method = PWSTR::null();
                                if unsafe { request.Uri(&mut uri) }.is_err()
                                    || unsafe { request.Method(&mut method) }.is_err()
                                {
                                    return broker_deny_on_ui(&args, &event_env, 502, &event_trace, &event_stats);
                                }
                                let uri = take_pwstr(uri);
                                let method = take_pwstr(method);
                                if method != "GET"
                                    || !(if event_production {
                                        production_broker_url(&uri)
                                    } else {
                                        broker_owned_url(&uri, callback_port, &callback_session)
                                    })
                                {
                                    return broker_deny_on_ui(&args, &event_env, 403, &event_trace, &event_stats);
                                }
                                if event_stats.broken.load(Ordering::Acquire) {
                                    return broker_deny_on_ui(&args, &event_env, 502, &event_trace, &event_stats);
                                }
                                let production_resource = if event_production {
                                    // Keep interception of ALL source kinds:
                                    // excluding workers from the filter would
                                    // not deny them. Query the native event
                                    // interface and install a denial on failure.
                                    let Ok(args2) = args.cast::<ICoreWebView2WebResourceRequestedEventArgs2>() else {
                                        event_trace.record("production.resource.source-unavailable", "native request source interface unavailable");
                                        return broker_deny_on_ui(&args, &event_env, 502, &event_trace, &event_stats);
                                    };
                                    let mut source = COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_NONE;
                                    if unsafe { args2.RequestedSourceKind(&mut source) }.is_err() {
                                        event_trace.record("production.resource.source-unavailable", "native request source query failed");
                                        return broker_deny_on_ui(&args, &event_env, 502, &event_trace, &event_stats);
                                    }
                                    let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
                                    if unsafe { args.ResourceContext(&mut context) }.is_err() {
                                        return broker_deny_on_ui(&args, &event_env, 502, &event_trace, &event_stats);
                                    }
                                    let Some(admitted) = event_admission.resource(&method, &uri, &event_document_url, context, source) else {
                                        event_trace.record("production.resource.context-denied", "GET outside initial document/passive context authority");
                                        return broker_deny_on_ui(&args, &event_env, 403, &event_trace, &event_stats);
                                    };
                                    if admitted == ProductionResource::Document
                                        && uri != event_document_url
                                    {
                                        match event_generation.compare_exchange(
                                            1, 2, Ordering::AcqRel, Ordering::Acquire,
                                        ) {
                                            Ok(_) | Err(2) => {}
                                            _ => {
                                                production_fatal_feature_veto(
                                                    &event_trace, &event_stats,
                                                    "production.successor-resource-generation-denied",
                                                );
                                            }
                                        }
                                    }
                                    Some(admitted)
                                } else { None };
                                let deferral = match unsafe { args.GetDeferral() } {
                                    Ok(deferral) => deferral,
                                    Err(_) => {
                                        return broker_deny_on_ui(&args, &event_env, 502, &event_trace, &event_stats);
                                    }
                                };
                                let id = event_counter.fetch_add(1, Ordering::Relaxed) + 1;
                                let request_generation = event_generation.load(Ordering::Acquire);
                                let is_document = uri == event_document_url;
                                BROKER_PENDING.with(|pending| {
                                    pending.borrow_mut().insert(id, PendingBrokerRequest {
                                        args,
                                        deferral,
                                        environment: event_env.clone(),
                                        page_generation: request_generation,
                                        session: callback_session.clone(),
                                        url: uri.clone(),
                                        production_resource,
                                    });
                                });
                                event_stats.pending.fetch_add(1, Ordering::Relaxed);
                                if callback_fault.grouped_dependent_action() && !is_document {
                                    let expected_type = if callback_fault == BrokerFault::RendererXhrCancel {
                                        "xhr"
                                    } else { "fetch" };
                                    let expected_second = format!(
                                        "http://127.0.0.1:{}/xhr/broker/{}",
                                        callback_port, callback_session
                                    );
                                    if (id == 2 && uri != format!(
                                        "http://127.0.0.1:{}/{}/broker/{}",
                                        callback_port, expected_type, callback_session
                                    )) || (id == 3 && (callback_fault != BrokerFault::MultiPendingShutdown || uri != expected_second))
                                        || !(2..=3).contains(&id)
                                    {
                                        event_stats.broken.store(true, Ordering::Release);
                                        event_phase_a.note("unexpected-grouped-dependent-rejected");
                                        broker_drain_all_on_ui(502, &event_trace, &event_stats,
                                            &event_generation, &event_phase_a);
                                        return Ok(());
                                    }
                                    if callback_fault == BrokerFault::MultiPendingShutdown && id == 3 {
                                        // The broker's network worker is intentionally
                                        // serialized. Hold the second dependent COM
                                        // deferral locally without enqueuing a third
                                        // parent GET. Both must terminate on shutdown.
                                        event_phase_a.event(
                                            callback_fault.dependent_arm_event(),
                                            event_stats.pending.load(Ordering::Acquire)
                                        );
                                        event_trace.record(callback_fault.dependent_arm_stage(),
                                            "two native dependent WebView2 deferrals pending");
                                        return Ok(());
                                    }
                                    if id == 2 && callback_fault != BrokerFault::MultiPendingShutdown {
                                        event_phase_a.event(
                                            callback_fault.dependent_arm_event(),
                                            event_stats.pending.load(Ordering::Acquire)
                                        );
                                        event_trace.record(callback_fault.dependent_arm_stage(),
                                            "native renderer dependent WebView2 COM deferral pending");
                                    } else {
                                        event_phase_a.note("multi-pending-first-dependent-held");
                                    }
                                }
                                if callback_fault == BrokerFault::HostExitPending && id == 1 {
                                    event_phase_a.event("host-exit-with-pending-deferral", event_stats.pending.load(Ordering::Acquire));
                                    event_stats.fault_triggered.store(true, Ordering::Release);
                                    // Keep the real COM GetDeferral pending. The
                                    // unconfined parent terminates ONLY the
                                    // original owned host process handle with
                                    // code 87 after separately attesting a
                                    // live AppContainer browser child and this
                                    // exact native arming event. Exiting here
                                    // raced process-role observation and could
                                    // not prove browser startup.
                                    event_trace.record("broker.phase-a.host-exit.armed", "real GetDeferral pending; parent-owned host termination armed");
                                    return Ok(());
                                }
                                if callback_fault == BrokerFault::ShutdownPending && id == 1 {
                                    event_phase_a.event("shutdown-pending-drained", event_stats.pending.load(Ordering::Acquire));
                                    event_stats.fault_triggered.store(true, Ordering::Release);
                                    event_stats.broken.store(true, Ordering::Release);
                                    event_trace.record("broker.phase-a.shutdown-pending.armed", "real pending deferral completing before shutdown");
                                    let drained = broker_drain_all_on_ui(
                                        503, &event_trace, &event_stats, &event_generation, &event_phase_a
                                    );
                                    event_phase_a.note(if drained > 0 { "shutdown-deferrals-completed" } else { "shutdown-no-deferrals" });
                                    return Ok(());
                                }
                                if callback_fault == BrokerFault::DependentDrain && !is_document {
                                    if event_held_dependent
                                        .compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire)
                                        .is_ok()
                                    {
                                        // Hold a genuine subresource deferral,
                                        // without forwarding a request, until a
                                        // *second* independent WebView2 context
                                        // arrives. No sleep or fabricated GET.
                                        event_phase_a.note("first-dependent-deferral-held");
                                        return Ok(());
                                    }
                                    event_phase_a.event(
                                        "two-dependent-deferrals-observed",
                                        event_stats.pending.load(Ordering::Acquire),
                                    );
                                    event_stats.fault_triggered.store(true, Ordering::Release);
                                    event_stats.broken.store(true, Ordering::Release);
                                    let drained = broker_drain_all_on_ui(
                                        502, &event_trace, &event_stats, &event_generation, &event_phase_a
                                    );
                                    event_phase_a.dependent_drained.fetch_add(drained as u64, Ordering::Relaxed);
                                    event_trace.record("broker.phase-a.dependent-drained", "multiple real pending WebView2 resource deferrals denied");
                                    return Ok(());
                                }
                                if callback_fault == BrokerFault::DependentTimeout && !is_document {
                                    // Only the exact fixed renderer-initiated
                                    // same-origin Fetch can enter this seam. A
                                    // second dependent request is not allowed
                                    // to silently reuse another native ticket.
                                    let expected_fetch = format!(
                                        "http://127.0.0.1:{}/fetch/broker/{}",
                                        callback_port, callback_session
                                    );
                                    if id != 2 || uri != expected_fetch {
                                        event_stats.broken.store(true, Ordering::Release);
                                        event_phase_a.note("unexpected-dependent-fetch-rejected");
                                        broker_drain_all_on_ui(
                                            502, &event_trace, &event_stats, &event_generation, &event_phase_a
                                        );
                                        return Ok(());
                                    }
                                    event_phase_a.event("dependent-fetch-deferral-pending", event_stats.pending.load(Ordering::Acquire));
                                    event_trace.record(
                                        "broker.phase-a.dependent-timeout.armed",
                                        "actual renderer dependent Fetch WebView2 COM deferral pending",
                                    );
                                }
                                if callback_fault == BrokerFault::PageRace && id == 1 {
                                    event_phase_a.event(
                                        "page-generation-invalidated-with-pending-deferral",
                                        event_stats.pending.load(Ordering::Acquire),
                                    );
                                    event_stats.fault_triggered.store(true, Ordering::Release);
                                    // The parent must not release its valid 200
                                    // until this exact stage was emitted.
                                    event_generation.fetch_add(1, Ordering::AcqRel);
                                    event_trace.record("broker.phase-a.page-invalidated", "page generation incremented with live COM deferral");
                                    event_phase_a.navigation_attempted.fetch_add(1, Ordering::Relaxed);
                                    if unsafe { event_core.Navigate(&HSTRING::from("about:blank")) }.is_err() {
                                        event_phase_a.note("native-navigation-attempt-failed");
                                    } else {
                                        event_phase_a.note("native-navigation-attempt-accepted");
                                    }
                                }
                                if callback_fault == BrokerFault::RendererCrashPending
                                    && !is_document
                                    && event_observer.scripted.load(Ordering::Acquire)
                                {
                                    event_phase_a.event(
                                        "renderer-termination-with-pending-dependent-deferral-armed",
                                        event_stats.pending.load(Ordering::Acquire),
                                    );
                                    event_stats.fault_triggered.store(true, Ordering::Release);
                                    // A DevTools Page.crash dispatch only
                                    // confirmed method invocation, not actual
                                    // renderer death in physical case xyMLZl.
                                    // Instead arm the parent to terminate its
                                    // *independently token-proven retained*
                                    // exact renderer HANDLE. The native
                                    // ProcessFailed event must then drain this
                                    // pending COM deferral or the test fails.
                                    event_trace.record(
                                        "broker.phase-a.renderer-crash.armed",
                                        "native renderer JS observed; real dependent COM deferral pending",
                                    );
                                    return Ok(());
                                }
                                if matches!(
                                    callback_fault,
                                    BrokerFault::BrowserCrashPending
                                ) && id == 1 {
                                    event_phase_a.event("native-crash-with-pending-deferral-armed", event_stats.pending.load(Ordering::Acquire));
                                    event_stats.fault_triggered.store(true, Ordering::Release);
                                    let method = if callback_fault == BrokerFault::RendererCrashPending {
                                        "Page.crash"
                                    } else {
                                        "Browser.crash"
                                    };
                                    let completion_trace = event_trace.clone();
                                    let completion_stats = event_stats.clone();
                                    let completion_generation = event_generation.clone();
                                    let completion_phase = event_phase_a.clone();
                                    let completion = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                                        move |result, _| {
                                            if result.is_err() {
                                                completion_phase.note("native-crash-command-rejected");
                                                completion_trace.error("broker.phase-a.native-crash.failed", "fixed native crash command rejected");
                                                completion_stats.errors.fetch_add(1, Ordering::Relaxed);
                                                completion_stats.broken.store(true, Ordering::Release);
                                                broker_drain_all_on_ui(
                                                    502, &completion_trace, &completion_stats,
                                                    &completion_generation, &completion_phase,
                                                );
                                            }
                                            Ok(())
                                        },
                                    ));
                                    if unsafe {
                                        event_core.CallDevToolsProtocolMethod(
                                            &HSTRING::from(method),
                                            &HSTRING::from("{}"),
                                            &completion,
                                        )
                                    }.is_ok() {
                                        event_phase_a.native_crash_dispatched.fetch_add(1, Ordering::Relaxed);
                                        event_trace.record("broker.phase-a.native-crash.dispatched", "fixed native crash COM method dispatched");
                                    } else {
                                        event_phase_a.note("native-crash-method-unavailable");
                                        event_stats.errors.fetch_add(1, Ordering::Relaxed);
                                        event_stats.broken.store(true, Ordering::Release);
                                        broker_drain_all_on_ui(
                                            502, &event_trace, &event_stats, &event_generation, &event_phase_a,
                                        );
                                    }
                                    // A native ProcessFailed or BrowserProcessExited
                                    // callback (never an artificial sleep)
                                    // completes/fails every outstanding deferral.
                                    return Ok(());
                                }
                                if callback_fault == BrokerFault::Cancel {
                                    event_stats.fault_triggered.store(true, Ordering::Release);
                                    event_stats.cancelled.fetch_add(1, Ordering::Relaxed);
                                    event_stats.denied.fetch_add(1, Ordering::Relaxed);
                                    event_stats.broken.store(true, Ordering::Release);
                                    event_trace.record("broker.fault.cancelled", "pending COM deferral cancelled locally");
                                    broker_finish_on_ui(
                                        id, BrokerPayload::denied(503), &event_trace, &event_stats, &event_generation, &event_phase_a,
                                    );
                                    return Ok(());
                                }
                                let native_successor = event_production
                                    && production_resource == Some(ProductionResource::Document)
                                    && uri != event_document_url;
                                if callback_tx.try_send(BrokerTicket {
                                    id,
                                    url: uri,
                                    session: callback_session.clone(),
                                    page_generation: request_generation,
                                    resource_class: production_resource.map(ProductionResource::wire_class),
                                    native_successor,
                                    production_ready: None,
                                }).is_err() {
                                    event_stats.denied.fetch_add(1, Ordering::Relaxed);
                                    broker_finish_on_ui(
                                        id, BrokerPayload::denied(503), &event_trace, &event_stats, &event_generation, &event_phase_a,
                                    );
                                } else {
                                    event_stats.forwarded.fetch_add(1, Ordering::Relaxed);
                                }
                                Ok(())
                            }
                        ));
                        let mut token = 0;
                        unsafe {
                            core.add_WebResourceRequested(&handler, &mut token)?;
                        }
                        callback_stats.hook_ready.store(true, Ordering::Release);
                        callback_trace.record("broker.hook.ready", "HTTP HTTPS all contexts and sources filtered");
                        if callback_production {
                            // Real COM effective UDF and renderer/browser role
                            // before any remote Navigate. Parent MUST separately
                            // attest live original Handles / SID / capabilities
                            // / Job, then send requestId0 204 to continue.
                            let ready = native_production_ready(&environment, &core, &callback_udf, &callback_session_for_ready)
                                .map_err(|reason| windows::core::Error::new(
                                    windows::core::HRESULT(0x80004005u32 as i32), reason))?;
                            callback_ready_tx.try_send(BrokerTicket {
                                id: 0, url: callback_url.clone(),
                                session: callback_session_for_ready.clone(), page_generation: 1,
                                resource_class: None,
                                native_successor: false,
                                production_ready: Some(ready),
                            }).map_err(|_| windows::core::Error::new(
                                windows::core::HRESULT(0x80004005u32 as i32),
                                "production parent broker readiness queue unavailable"))?;
                            callback_trace.record("production.ready.armed", "native COM effective UDF and renderer/browser role verified; awaiting parent");
                            return Ok(());
                        }
                        if callback_fault == BrokerFault::AbnormalExit {
                            // The runner terminates this bounded, real WebView2
                            // process to exercise job cleanup. Never navigate or
                            // issue a broker GET in this mode.
                            callback_stats.fault_triggered.store(true, Ordering::Release);
                            callback_trace.record("broker.fault.abnormal_exit.armed", "real WebView2 ready; navigation suppressed");
                            return Ok(());
                        }
                        unsafe { core.Navigate(&HSTRING::from(callback_url))?; }
                        callback_trace.record("broker.document.navigate", "controlled broker document navigation dispatched");
                        Ok(())
                    })();
                    if let Err(error) = installed {
                        callback_stats.errors.fetch_add(1, Ordering::Relaxed);
                        callback_stats.broken.store(true, Ordering::Release);
                        callback_trace.error("broker.hook.failed", &format!("HRESULT {}", error.code().0));
                    }
                }).inspect_err(|e| {
                    init_trace.error("broker.hook.dispatch.failed", &e.to_string());
                })?;

                let monitor_trace = init_trace.clone();
                let monitor_stats = setup_stats.clone();
                let monitor_observer = setup_observer.clone();
                let monitor_semantic = semantic.clone();
                let monitor_generation = page_generation.clone();
                let monitor_phase_a = phase_a.clone();
                let monitor_grouped_completed = grouped_completed.clone();
                let monitor_production = production;
                let monitor_fixture_document_url = document_url.clone();
                let app_handle = app.handle().clone();
                thread::spawn(move || {
                    let start = Instant::now();
                    let mut script_at = None;
                    let mut broken_at = None;
                    let mut os_browser_acknowledged = false;
                    let mut grouped_dispatched = false;
                    let max_runtime = if monitor_production {
                        PRODUCTION_SESSION_LIMIT
                    } else {
                        WATCHDOG
                    };
                    while start.elapsed() < max_runtime {
                        if let Ok(rows) = inventory(pid) {
                            if let Ok(mut owned) = monitor_observer.processes.lock() {
                                for row in rows { owned.insert(row.pid, row); }
                            }
                        }
                        if monitor_observer.scripted.load(Ordering::Acquire) && script_at.is_none() {
                            script_at = Some(Instant::now());
                        }
                        if fault.awaits_parent_os_browser_proof() && !os_browser_acknowledged {
                            // Pre-document cancellation/shutdown can finish
                            // genuine COM 503 before Win32_Process returns the
                            // child role. Wait for the case-owned parent to
                            // attest an original, live OS HANDLE + SID/job;
                            // a missing/malformed marker hits the existing
                            // WATCHDOG, never a successful physical receipt.
                            if fs::read(root.join(PHASE_A_OS_BROWSER_ACK_FILE))
                                .is_ok_and(|bytes| bytes == PHASE_A_OS_BROWSER_ACK_BYTES)
                            {
                                os_browser_acknowledged = true;
                                monitor_phase_a.note("independent-os-browser-acknowledged");
                                monitor_trace.record(
                                    "broker.phase-a.parent-os-browser-verified",
                                    "parent independently attested live browser and zero-capability job",
                                );
                            }
                        }
                        if fault.grouped_dependent_action() && !grouped_dispatched {
                            let required_pending = if fault == BrokerFault::MultiPendingShutdown { 2 } else { 1 };
                            if monitor_stats.pending.load(Ordering::Acquire) >= required_pending
                                && monitor_observer.scripted.load(Ordering::Acquire)
                                && fs::read(root.join(PHASE_A_DEPENDENT_ACK_FILE))
                                    .is_ok_and(|bytes| bytes == PHASE_A_DEPENDENT_ACK_BYTES)
                            {
                                grouped_dispatched = true;
                                monitor_phase_a.note("independent-parent-dependent-request-acknowledged");
                                monitor_trace.record("broker.phase-a.parent-dependent-verified",
                                    "independent exact parent request and live browser/renderer original HANDLEs attested");
                                if let Err(reason) = dispatch_grouped_phase_a_action(
                                    &app_handle, fault, monitor_fixture_document_url.clone(),
                                    GroupedFixtureCompletion { trace: monitor_trace.clone(), stats: monitor_stats.clone(), page_generation: monitor_generation.clone(), phase: monitor_phase_a.clone(), completed: monitor_grouped_completed.clone() },
                                ) {
                                    monitor_stats.broken.store(true, Ordering::Release);
                                    monitor_trace.error("broker.phase-a.grouped.dispatch-failed", &reason);
                                }
                            }
                        }
                        // A renderer-crash fixture cannot close the host just
                        // because its test document executed two seconds ago.
                        // The separately owned Windows runner must first find
                        // a live renderer, verify its original process HANDLE,
                        // token and job membership, then terminate precisely
                        // that handle. Keep the pending COM deferral armed until
                        // native ProcessFailed arrives (or the existing hard
                        // WATCHDOG bounds the case). This is an event barrier,
                        // not a longer sleep or permission to infer a crash.
                        let awaiting_renderer_failure = fault.awaits_actual_renderer_failure(
                            monitor_stats.pending.load(Ordering::Acquire) != 0,
                            monitor_phase_a.process_failed.load(Ordering::Acquire) != 0,
                        );
                        let awaiting_grouped_action = fault.grouped_dependent_action()
                            && !monitor_grouped_completed.load(Ordering::Acquire);
                        if !monitor_production && !awaiting_renderer_failure && !awaiting_grouped_action
                            && (!fault.awaits_parent_os_browser_proof() || os_browser_acknowledged)
                            && script_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
                            && (fault != BrokerFault::None
                                || monitor_semantic.finished.load(Ordering::Acquire)
                                || script_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)))
                        {
                            break;
                        }
                        if monitor_stats.broken.load(Ordering::Acquire)
                            && !awaiting_grouped_action
                            && (!fault.awaits_parent_os_browser_proof() || os_browser_acknowledged)
                        {
                            // Allow a bounded UI-thread dispatch to complete the
                            // synthetic 502/503/504 and its COM deferral before
                            // stopping WebView2 for a fault-injection case.
                            let since = broken_at.get_or_insert_with(Instant::now);
                            let forwarded = monitor_stats.forwarded.load(Ordering::Acquire);
                            let answered = monitor_stats.answered.load(Ordering::Acquire);
                            if (answered >= forwarded && monitor_stats.pending.load(Ordering::Acquire) == 0)
                                || since.elapsed() >= Duration::from_millis(900) {
                                break;
                            }
                        }
                        thread::sleep(Duration::from_millis(120));
                    }
                    if (fault.is_phase_a() || monitor_production)
                        && monitor_stats.pending.load(Ordering::Acquire) != 0 {
                        // Do not tear down Tauri with an outstanding native
                        // deferral. The existing global watchdog is the only
                        // fallback when a prerequisite WebView2 event never
                        // arrives. Drain on the UI apartment and wait for an
                        // explicit acknowledgment, not an arbitrary delay.
                        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                        let trace = monitor_trace.clone();
                        let stats = monitor_stats.clone();
                        let phase = monitor_phase_a.clone();
                        let generation = monitor_generation.clone();
                        let dispatched = app_handle.run_on_main_thread(move || {
                            stats.broken.store(true, Ordering::Release);
                            phase.note("watchdog-draining-unresolved-deferrals");
                            let drained = broker_drain_all_on_ui(
                                504, &trace, &stats, &generation, &phase
                            );
                            let _ = ack_tx.send(drained);
                        });
                        if dispatched.is_err()
                            || ack_rx.recv_timeout(Duration::from_secs(2)).is_err()
                        {
                            monitor_trace.error("broker.phase-a.watchdog-drain.failed", "native deferral completion acknowledgement unavailable");
                            std::process::exit(1);
                        }
                    }
                    let scripted = monitor_observer.scripted.load(Ordering::Acquire);
                    let children: Vec<_> = monitor_observer.processes.lock()
                        .map(|held| held.values().cloned().collect())
                        .unwrap_or_default();
                    let webview_pids: Vec<_> = children.iter()
                        .filter(|p| p.image_name.eq_ignore_ascii_case("msedgewebview2.exe"))
                        .map(|p| p.pid).collect();
                    let ready = monitor_stats.hook_ready.load(Ordering::Acquire);
                    let forwarded = monitor_stats.forwarded.load(Ordering::Acquire);
                    let answered = monitor_stats.answered.load(Ordering::Acquire);
                    let errors = monitor_stats.errors.load(Ordering::Acquire);
                    let (semantic_status, semantic_error, semantic_proof) = monitor_semantic.receipt();
                    let semantic_current = semantic_proof.as_ref().is_some_and(|proof| {
                        proof.page_generation == monitor_generation.load(Ordering::Acquire)
                            && !monitor_stats.broken.load(Ordering::Acquire)
                    });
                    let semantic_status = if semantic_status == "verified" && !semantic_current {
                        "invalidated"
                    } else {
                        semantic_status
                    };
                    let semantic_proof = if semantic_current { semantic_proof } else { None };
                    let success = if monitor_production {
                        ready && !webview_pids.is_empty() && forwarded > 0
                            && answered > 0 && errors == 0
                            && monitor_stats.pending.load(Ordering::Acquire) == 0
                            && !monitor_stats.broken.load(Ordering::Acquire)
                    } else {
                        fault == BrokerFault::None && ready && scripted && !webview_pids.is_empty()
                            && forwarded > 0 && answered > 0 && errors == 0
                            && monitor_stats.pending.load(Ordering::Acquire) == 0
                            && !monitor_stats.broken.load(Ordering::Acquire)
                    };
                    result_from_thread.store(success, Ordering::Release);
                    report(&root, &json!({
                        "kind": "clack-browser-host",
                        "mode": if monitor_production { "production-broker" } else { "brokered-child" },
                        "brokerFaultMode": fault.label(),
                        "brokerFaultTriggered": monitor_stats.fault_triggered.load(Ordering::Acquire),
                        "brokerTimeouts": monitor_stats.timeouts.load(Ordering::Acquire),
                        "brokerCancelled": monitor_stats.cancelled.load(Ordering::Acquire),
                        "hostPid": pid,
                        "hostToken": token,
                        "appContainer": token.app_container,
                        "udf": udf,
                        "fixtureHost": if monitor_production { None } else { Some("127.0.0.1") },
                        "fixturePort": if monitor_production { None } else { Some(port) },
                        "fixtureNonce": if monitor_production { None } else { Some(args.nonce) },
                        "brokerHookReady": ready,
                        "brokerIntercepted": monitor_stats.intercepted.load(Ordering::Acquire),
                        "brokerForwarded": forwarded,
                        "brokerAnswered": answered,
                        "brokerPendingCount": monitor_stats.pending.load(Ordering::Acquire),
                        "brokerDenied": monitor_stats.denied.load(Ordering::Acquire),
                        "brokerErrors": errors,
                        "brokerLastSyntheticStatus": monitor_stats.last_synthetic_status(),
                        "brokerCompleted2xx": monitor_stats.status_2xx.load(Ordering::Acquire),
                        "brokerCompleted4xx": monitor_stats.status_4xx.load(Ordering::Acquire),
                        "brokerCompleted5xx": monitor_stats.status_5xx.load(Ordering::Acquire),
                        "brokerSynthetic502": monitor_stats.synthetic_502.load(Ordering::Acquire),
                        "brokerSynthetic503": monitor_stats.synthetic_503.load(Ordering::Acquire),
                        "brokerSynthetic504": monitor_stats.synthetic_504.load(Ordering::Acquire),
                        "scriptObserved": scripted,
                        "rendererDomProof": scripted,
                        "brokerSemanticSnapshotStatus": semantic_status,
                        "brokerSemanticSnapshotVerified": semantic_current,
                        "brokerSemanticSnapshotError": semantic_error,
                        "brokerSemanticSnapshot": semantic_proof,
                        "phaseA": if fault.is_phase_a() {
                            Some(monitor_phase_a.receipt(fault, &monitor_stats))
                        } else {
                            None
                        },
                        "webviewProcessIds": webview_pids,
                        "processes": children,
                        "elapsedMs": start.elapsed().as_millis(),
                        "success": success,
                        "error": if !ready { Some("native WebView2 HTTP/HTTPS request interception unavailable") }
                            else if errors != 0 { Some("broker pipe or COM request failed") }
                            else if fault != BrokerFault::None && !monitor_stats.fault_triggered.load(Ordering::Acquire) { Some("configured broker fault was not observed") }
                            else if fault != BrokerFault::None { Some("acceptance-only broker fault triggered") }
                            else if !scripted { Some("brokered renderer document title not observed") }
                            else if forwarded == 0 || answered == 0 { Some("brokered request/response proof missing") }
                            else if webview_pids.is_empty() { Some("WebView2 child process not observed") }
                            else { None::<&str> },
                    }), &monitor_trace);
                    app_handle.exit(if success { 0 } else { 1 });
                });
                init_trace.record("broker.tauri.setup.ok", "broker UI and monitor scheduled");
                Ok(())
            })
            .build(context).map_err(|e| format!("brokered WebView2 host init: {e}"))?;
        trace.record(
            "broker.tauri.run",
            "entering native brokered WebView2 event loop",
        );
        app.run(|_, _| {});
        if !result_flag.load(Ordering::Acquire) {
            trace.error(
                "broker.tauri.no_success",
                "event loop ended without brokered renderer proof",
            );
            std::process::exit(1);
        }
        Ok(())
    }

    fn run(args: Args, trace: Arc<StartupTrace>) -> Result<(), String> {
        if args.mode == Mode::ProductionBroker
            && [
                "WEBVIEW2_USER_DATA_FOLDER",
                "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
                "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
                "WEBVIEW2_PIPE_FOR_SCRIPT_DEBUGGER",
                "WEBVIEW2_WAIT_FOR_SCRIPT_DEBUGGER",
                "WEBVIEW2_RELEASE_CHANNEL_PREFERENCE",
            ]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
        {
            // No ambient executable/flags/UDF/debug override may silently
            // change the actual host process or persistent storage boundary.
            return Err("production WebView2 environment override denied".into());
        }
        trace.record(
            "environment.checked",
            &format!(
                "webviewUdfOverride {} webviewExecutableOverride {} webviewArgumentsPresent {} tempPresent {} tmpPresent {} localAppDataPresent {} appDataPresent {} cwdAccessible {}",
                std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_some(),
                std::env::var_os("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER").is_some(),
                std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_some(),
                std::env::var_os("TEMP").is_some(),
                std::env::var_os("TMP").is_some(),
                std::env::var_os("LOCALAPPDATA").is_some(),
                std::env::var_os("APPDATA").is_some(),
                std::env::current_dir().is_ok(),
            ),
        );
        trace.record("identity.token.begin", "querying current process token");
        let token = own_token().inspect_err(|e| {
            trace.error("identity.token.failed", e);
        })?;
        trace.record(
            "identity.token.ok",
            &format!(
                "appContainer {} capabilityCount {} appContainerSid {}",
                token.app_container,
                token.capability_sids.len(),
                token.app_container_sid.as_deref().unwrap_or("none")
            ),
        );
        match args.mode {
            Mode::Isolated | Mode::Brokered | Mode::ProductionBroker
                if !token.app_container || !token.capability_sids.is_empty() =>
            {
                return Err(format!("isolated child requires AppContainer no-capabilities token, actual container={} capabilities={}",
                    token.app_container, token.capability_sids.len()));
            }
            Mode::PositiveControl if token.app_container => {
                return Err("positive control requires ordinary token".into())
            }
            _ => {}
        }
        trace.record("identity.mode.ok", "token matches acceptance mode");
        trace.record("udf.entropy.begin", "requesting unique UDF entropy");
        let mut bytes = [0u8; 12];
        getrandom::fill(&mut bytes).map_err(|e| {
            trace.error("udf.entropy.failed", &e.to_string());
            format!("UDF entropy: {e}")
        })?;
        trace.record("udf.entropy.ok", "unique UDF entropy acquired");
        let salt = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let udf = if args.mode == Mode::ProductionBroker {
            args.root.join("udf")
        } else {
            args.root
                .join(format!("webview2-{}-{salt}", std::process::id()))
        };
        if args.mode == Mode::ProductionBroker {
            use std::os::windows::fs::MetadataExt;
            // The production parent creates a fresh, private session UDF and
            // ACLs it only to the exact AppContainer SID BEFORE launching the
            // child. Never allow a symlink, junction, or other reparse-point
            // replacement to redirect cookies/storage into another profile.
            let md = udf
                .symlink_metadata()
                .map_err(|_| "production parent UDF missing")?;
            if !md.is_dir()
                || md.file_type().is_symlink()
                || md.file_attributes() & 0x400 != 0
                || udf.canonicalize().ok().as_deref() != Some(udf.as_path())
            {
                return Err("production UDF must be exact private, non-reparse directory".into());
            }
        }
        trace.record("udf.create.begin", "creating unique case-owned UDF");
        if args.mode != Mode::ProductionBroker {
            fs::create_dir(&udf).map_err(|e| {
                trace.error("udf.create.failed", &io_error(&e));
                format!("create unique UDF: {e}")
            })?;
        }
        trace.record("udf.create.ok", "unique case-owned UDF created");
        trace.record("udf.access.begin", "probing read write and delete access");
        udf_access_probe(&udf, &trace).map_err(|e| {
            trace.error("udf.access.failed", &io_error(&e));
            format!("UDF access: {e}")
        })?;
        trace.record(
            "udf.access.ok",
            "host token has UDF read write delete access",
        );
        if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_some() {
            trace.record(
                "udf.override.present",
                "environment may override requested data directory",
            );
        }
        if matches!(args.mode, Mode::Brokered | Mode::ProductionBroker) {
            return run_brokered(args, trace, token, udf);
        }
        let observer = Arc::new(Observed::default());
        let marker = format!("{RENDER_MARKER}{}", args.nonce);
        let fixture_mode = if args.mode == Mode::Isolated {
            "isolated"
        } else {
            "control"
        };
        let html = fixture_html(args.fixture_port, &args.nonce, fixture_mode);
        let inject_html = format!(
            "document.open();document.write({});document.close();",
            serde_json::to_string(&html).map_err(|e| e.to_string())?
        );
        trace.record("fixture.prepared", "fixed loopback fixture encoded");
        let root = args.root.clone();
        let mode = args.mode;
        let pid = std::process::id();
        trace.record("tauri.context.begin", "constructing Tauri context");
        let mut context = tauri::generate_context!();
        context.config_mut().app.windows.clear();
        trace.record(
            "tauri.context.ok",
            "Tauri context configured without default windows",
        );
        let on_load = observer.clone();
        let on_title = observer.clone();
        let title_marker = marker.clone();
        let on_run = observer.clone();
        let result_flag = Arc::new(AtomicBool::new(false));
        let result_from_thread = result_flag.clone();
        let load_trace = trace.clone();
        let setup_trace = trace.clone();
        let title_trace = trace.clone();
        let monitor_trace = trace.clone();
        trace.record("tauri.builder.begin", "constructing Tauri builder");
        let builder = tauri::Builder::default()
            .on_page_load(move |_webview, event| {
                if matches!(event.event(), PageLoadEvent::Finished) {
                    load_trace.record("tauri.page.finished", "WebView document load finished");
                    on_load.loaded.store(true, Ordering::Release);
                    if event.url().as_str().contains(&marker) {
                        on_load.scripted.store(true, Ordering::Release);
                        load_trace.record("tauri.page.marker", "WebView document marker observed");
                    }
                }
            })
            .setup(move |app| {
                setup_trace.record("tauri.setup.enter", "Tauri setup callback entered");
                setup_trace.record("webview.controller.begin", "building hidden WebView2 controller");
                let webview = WebviewWindowBuilder::new(
                    app, "browser-host",
                    WebviewUrl::External("about:blank".parse().map_err(std::io::Error::other)?),
                )
                .visible(false)
                // The zero-capability AppContainer cannot register an OS drag/drop target.
                // This hidden acceptance window never accepts native file drops.
                .drag_and_drop(false)
                .data_directory(udf.clone())
                .on_document_title_changed(move |_webview, title| {
                    if title == title_marker {
                        on_title.scripted.store(true, Ordering::Release);
                        title_trace.record("webview.dom.marker", "native DOM title event observed");
                    }
                })
                .build()
                .inspect_err(|e| {
                    setup_trace.error("webview.controller.failed", &error_chain(e));
                })?;
                setup_trace.record("webview.controller.ok", "hidden WebView2 controller created");
                // Initial about:blank does not necessarily dispatch an ordinary
                // navigation-completed event. The controller exists here; send
                // the fixed HTML immediately through the real WebView2 engine.
                setup_trace.record("webview.eval.begin", "sending fixed HTML into controller");
                webview.eval(&inject_html).inspect_err(|e| {
                    setup_trace.error("webview.eval.failed", &error_chain(e));
                })?;
                setup_trace.record("webview.eval.ok", "fixed HTML dispatched to controller");
                let app = app.handle().clone();
                setup_trace.record("watchdog.spawn.begin", "starting bounded child monitor");
                thread::spawn(move || {
                    let start = Instant::now();
                    let mut script_at = None;
                    loop {
                        if let Ok(rows) = inventory(pid) {
                            if let Ok(mut owned) = on_run.processes.lock() {
                                for row in rows { owned.insert(row.pid, row); }
                            }
                        }
                        if on_run.scripted.load(Ordering::Acquire) && script_at.is_none() {
                            script_at = Some(Instant::now());
                        }
                        if script_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
                            || start.elapsed() >= WATCHDOG { break; }
                        thread::sleep(Duration::from_millis(120));
                    }
                    let loaded = on_run.loaded.load(Ordering::Acquire);
                    let scripted = on_run.scripted.load(Ordering::Acquire);
                    let children: Vec<_> = on_run.processes.lock()
                        .map(|held| held.values().cloned().collect())
                        .unwrap_or_default();
                    let webview_pids: Vec<u32> = children.iter()
                        .filter(|p| p.image_name.eq_ignore_ascii_case("msedgewebview2.exe"))
                        .map(|p| p.pid).collect();
                    // A verified native title event proves the DOM script ran
                    // even when about:blank has no PageLoad Finished callback.
                    let success = scripted && !webview_pids.is_empty();
                    result_from_thread.store(success, Ordering::Release);
                    monitor_trace.record(
                        "watchdog.complete",
                        &format!("scripted {} webviewChildren {} success {}", scripted, webview_pids.len(), success),
                    );
                    report(&root, &json!({
                        "kind":"clack-browser-host",
                        "mode":if mode == Mode::Isolated {"isolated-child"} else {"positive-control"},
                        "hostPid":pid,
                        "hostToken":token,
                        "appContainer":token.app_container,
                        "udf":udf,
                        "fixtureHost":"127.0.0.1",
                        "fixturePort":args.fixture_port,
                        "fixtureNonce":args.nonce,
                        "webviewLoadFinished":loaded,
                        "scriptObserved":scripted,
                        "rendererDomProof":scripted,
                        "webviewProcessIds":webview_pids,
                        "processes":children,
                        "elapsedMs":start.elapsed().as_millis(),
                        "success":success,
                        "error":if !scripted { Some("native renderer DOM title / JS navigation not observed") }
                                 else if webview_pids.is_empty() { Some("WebView2 child process not observed") }
                                 else { None::<&str> },
                    }), &monitor_trace);
                    app.exit(if success { 0 } else { 1 });
                });
                setup_trace.record("tauri.setup.ok", "controller and bounded monitor initialized");
                Ok(())
            });
        trace.record("tauri.build.begin", "initializing native Tauri runtime");
        let app = builder.build(context).map_err(|e| {
            trace.error("tauri.build.failed", &error_chain(&e));
            format!("WebView2 host init: {e}")
        })?;
        trace.record("tauri.build.ok", "native Tauri runtime initialized");
        trace.record("tauri.run.begin", "entering native event loop");
        app.run(|_, _| {});
        trace.record("tauri.run.returned", "native event loop finished");
        if !result_flag.load(Ordering::Acquire) {
            // Tauri's run callback may return normally even following
            // AppHandle::exit(1); keep the process exit code trustworthy.
            trace.error(
                "tauri.run.no_success",
                "event loop ended without successful renderer proof",
            );
            std::process::exit(1);
        }
        Ok(())
    }

    pub fn main() {
        let trace = Arc::new(StartupTrace::new());
        let panic_trace = trace.clone();
        std::panic::set_hook(Box::new(move |info| panic_trace.panic(info)));
        trace.record(
            "process.entry",
            "panic hook installed before argument parsing",
        );
        match own_parent_pid() {
            Ok(parent) => trace.record("process.identity", &format!("parentPid {parent}")),
            Err(e) => trace.error("process.parent.unavailable", &e),
        }
        trace.record("args.parse.begin", "parsing bounded acceptance arguments");
        let mut validated_root = None;
        let result = match args() {
            Ok(args) => {
                validated_root = Some(args.root.clone());
                trace.attach_case_root(&args.root);
                trace.record(
                    "args.parse.ok",
                    "validated absolute case root and fixture arguments",
                );
                run(args, trace.clone())
            }
            Err(e) => {
                trace.error("args.parse.failed", &e);
                Err(e)
            }
        };
        if let Err(error) = result {
            trace.error("process.failed", &error);
            let failed = json!({"kind":"clack-browser-host","hostPid":std::process::id(),
                "success":false,"error":safe_detail(&error)});
            if let Some(root) = validated_root {
                report(&root, &failed, &trace);
            } else {
                println!("{failed}");
            }
            std::process::exit(1);
        }
        trace.record("process.success", "acceptance host exited successfully");
    }

    #[cfg(test)]
    mod broker_contract_tests {
        use super::*;

        const NONCE: &str = "0123456789abcdef0123456789abcdef";

        #[test]
        fn control_turn_requires_an_exact_host_issued_nonce_and_monotonic_choice() {
            let claim = json!({"version":2,"kind":"control-turn-claim",
                "session":NONCE,"turnId":7});
            assert_eq!(
                validate_control_turn_choice(claim.to_string().as_bytes(), NONCE, 7),
                Ok(true)
            );
            let skip = json!({"version":2,"kind":"control-turn-continue",
                "session":NONCE,"turnId":7});
            assert_eq!(
                validate_control_turn_choice(skip.to_string().as_bytes(), NONCE, 7),
                Ok(false)
            );
            assert!(validate_control_turn_choice(claim.to_string().as_bytes(), NONCE, 8).is_err());
            assert!(
                validate_control_turn_choice(claim.to_string().as_bytes(), "other", 7).is_err()
            );
            for (field, value) in [
                ("kind", json!("act-element")),
                ("version", json!(1)),
                ("session", json!("forged")),
                ("turnId", json!(8)),
            ] {
                let mut corrupted = claim.clone();
                corrupted[field] = value;
                assert!(
                    validate_control_turn_choice(corrupted.to_string().as_bytes(), NONCE, 7)
                        .is_err()
                );
            }
            let mut extra = claim;
            extra["approvalId"] = json!("not-an-authorization");
            assert!(validate_control_turn_choice(extra.to_string().as_bytes(), NONCE, 7).is_err());
        }

        #[test]
        fn readiness_is_the_only_legal_control_turn_opt_in() {
            let normal = json!({"version":1,"session":NONCE,"requestId":0,
                "status":204,"contentType":"text/plain","bodyBase64":"","error":null});
            assert!(broker_reply(normal.to_string().as_bytes(), NONCE, 0).is_ok());
            let mut enabled = normal;
            enabled["controlTurns"] = json!(true);
            assert!(broker_reply(enabled.to_string().as_bytes(), NONCE, 0).is_ok());
            assert!(broker_reply(enabled.to_string().as_bytes(), NONCE, 1).is_err());
            enabled["controlTurns"] = json!(false);
            assert!(broker_reply(enabled.to_string().as_bytes(), NONCE, 0).is_err());
            enabled["controlTurns"] = json!(true);
            enabled["status"] = json!(200);
            assert!(broker_reply(enabled.to_string().as_bytes(), NONCE, 0).is_err());
        }

        #[test]
        fn sealed_pipe_decline_must_precede_next_v1_get_with_one_exclusive_reader() {
            let (mut child_read, mut parent_write) = local_pipe();
            let (mut parent_read, mut child_write) = local_pipe();
            let host = thread::spawn(move || {
                let offer = ChildControlTurnOffer {
                    version: 2,
                    kind: "control-turn-offer",
                    session: NONCE,
                    turn_id: 3,
                };
                broker_write_frame(&mut parent_write, &serde_json::to_vec(&offer).unwrap())
                    .unwrap();
                let choice = broker_read_frame(&mut parent_read, Duration::from_secs(1)).unwrap();
                assert_eq!(validate_control_turn_choice(&choice, NONCE, 3), Ok(false));
                // The real host broker worker can forward this GET only AFTER
                // the exact declined turn has been consumed on its single pipe.
                let get = json!({"version":1,"session":NONCE,"requestId":1,
                    "method":"GET","url":"https://example.org/","pageGeneration":1});
                broker_write_frame(&mut parent_write, get.to_string().as_bytes()).unwrap();
            });
            let first = broker_read_frame(&mut child_read, Duration::from_secs(1)).unwrap();
            let seen: serde_json::Value = serde_json::from_slice(&first).unwrap();
            assert_eq!(seen["kind"], "control-turn-offer");
            assert_eq!(seen["turnId"], 3);
            let skip = json!({"version":2,"kind":"control-turn-continue",
                "session":NONCE,"turnId":3});
            broker_write_frame(&mut child_write, skip.to_string().as_bytes()).unwrap();
            let next = broker_read_frame(&mut child_read, Duration::from_secs(1)).unwrap();
            let get: serde_json::Value = serde_json::from_slice(&next).unwrap();
            assert_eq!(get["version"], 1);
            assert_eq!(get["requestId"], 1);
            assert_eq!(get["method"], "GET");
            host.join().unwrap();
        }

        #[test]
        fn sealed_pipe_claim_keeps_v2_dom_terminal_before_following_v1_get() {
            let (mut child_read, mut parent_write) = local_pipe();
            let (mut parent_read, mut child_write) = local_pipe();
            let host = thread::spawn(move || {
                let offer = ChildControlTurnOffer {
                    version: 2,
                    kind: "control-turn-offer",
                    session: NONCE,
                    turn_id: 5,
                };
                broker_write_frame(&mut parent_write, &serde_json::to_vec(&offer).unwrap())
                    .unwrap();
                let choice = broker_read_frame(&mut parent_read, Duration::from_secs(1)).unwrap();
                assert_eq!(validate_control_turn_choice(&choice, NONCE, 5), Ok(true));
                let control = broker_read_frame(&mut parent_read, Duration::from_secs(1)).unwrap();
                let command: ParentDomRequest = serde_json::from_slice(&control).unwrap();
                assert_eq!(command.kind, "observe-dom");
                assert_eq!(command.session, NONCE);
                let terminal = json!({"version":2,"kind":"dom-snapshot","session":NONCE,
                    "observationId":command.observation_id,"pageGeneration":1,
                    "sourceId":command.source_id,"terminal":"denied","reason":"dom-unavailable",
                    "truncated":false,"visited":0,"omittedFields":0,"elements":[]});
                broker_write_frame(&mut parent_write, terminal.to_string().as_bytes()).unwrap();
                let get = json!({"version":1,"session":NONCE,"requestId":1,
                    "method":"GET","url":"https://example.org/","pageGeneration":1});
                broker_write_frame(&mut parent_write, get.to_string().as_bytes()).unwrap();
            });
            let offer = broker_read_frame(&mut child_read, Duration::from_secs(1)).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&offer).unwrap()["turnId"],
                5
            );
            let claim = json!({"version":2,"kind":"control-turn-claim",
                "session":NONCE,"turnId":5});
            broker_write_frame(&mut child_write, claim.to_string().as_bytes()).unwrap();
            let control = json!({"version":2,"kind":"observe-dom","session":NONCE,
                "observationId":1,"pageGeneration":1,"sourceId":"a".repeat(64)});
            broker_write_frame(&mut child_write, control.to_string().as_bytes()).unwrap();
            let response = broker_read_frame(&mut child_read, Duration::from_secs(1)).unwrap();
            let terminal: serde_json::Value = serde_json::from_slice(&response).unwrap();
            assert_eq!(terminal["kind"], "dom-snapshot");
            assert_eq!(terminal["terminal"], "denied");
            let next = broker_read_frame(&mut child_read, Duration::from_secs(1)).unwrap();
            let get: serde_json::Value = serde_json::from_slice(&next).unwrap();
            assert_eq!(get["version"], 1);
            assert_eq!(get["method"], "GET");
            host.join().unwrap();
        }

        #[test]
        fn only_exact_case_owned_get_urls_can_reach_the_parent() {
            assert!(broker_owned_url(
                &format!("http://127.0.0.1:1234/document/broker/{NONCE}"),
                1234,
                NONCE
            ));
            assert!(broker_owned_url(
                &format!("http://127.0.0.1:1234/deny/broker/{NONCE}"),
                1234,
                NONCE
            ));
            for url in [
                format!("http://[::1]:1234/document/broker/{NONCE}"),
                format!("https://127.0.0.1:1234/document/broker/{NONCE}"),
                format!("http://127.0.0.1:1234/document/broker/{NONCE}?extra=1"),
                format!("http://127.0.0.1:1235/document/broker/{NONCE}"),
                "http://127.0.0.1:1234/document/broker/other".to_owned(),
                format!("http://example.com:1234/document/broker/{NONCE}"),
            ] {
                assert!(
                    !broker_owned_url(&url, 1234, NONCE),
                    "url was incorrectly accepted: {url}"
                );
            }
        }

        #[test]
        fn parent_reply_must_match_session_id_and_bounded_body() {
            let body = BASE64.encode([0, 255, 1, 2]);
            let wire = json!({
                "version":1, "session":NONCE, "requestId":3, "status":200,
                "contentType":"image/png", "bodyBase64":body,
            });
            let bytes = serde_json::to_vec(&wire).unwrap();
            let ok = broker_reply(&bytes, NONCE, 3).unwrap();
            assert_eq!(ok.body, [0, 255, 1, 2]);
            assert!(broker_reply(&bytes, NONCE, 4).is_err());
            assert!(broker_reply(&bytes, "wrong", 3).is_err());
            let mut tampered = wire;
            tampered["contentType"] = json!("text/plain\r\nLocation: http://example.com/");
            assert!(broker_reply(&serde_json::to_vec(&tampered).unwrap(), NONCE, 3).is_err());
            tampered["contentType"] = json!("image/png");
            tampered["status"] = json!(302);
            assert!(broker_reply(&serde_json::to_vec(&tampered).unwrap(), NONCE, 3).is_err());
        }

        #[test]
        fn production_broker_reply_accepts_exact_font_and_script_types_only() {
            for mime in [
                "text/javascript",
                "font/woff",
                "font/woff2",
                "application/font-woff",
                "application/font-woff2",
                "application/vnd.ms-fontobject",
                "application/x-javascript",
                "image/webp",
                "image/avif",
                "font/ttf",
                "font/otf",
            ] {
                let wire = json!({
                    "version": 1, "session": NONCE, "requestId": 3,
                    "status": 200, "contentType": mime, "bodyBase64": "",
                });
                assert!(
                    broker_reply(&serde_json::to_vec(&wire).unwrap(), NONCE, 3).is_ok(),
                    "{mime}"
                );
            }
            let wire = json!({
                "version": 1, "session": NONCE, "requestId": 3,
                "status": 200, "contentType": "font/woff2\r\nLocation: http://127.0.0.1/", "bodyBase64": "",
            });
            assert!(broker_reply(&serde_json::to_vec(&wire).unwrap(), NONCE, 3).is_err());
        }

        #[test]
        fn broker_fault_flags_are_explicit_and_short_lived() {
            for label in [
                "none",
                "crash",
                "timeout",
                "no-intercept",
                "stale-id",
                "stale-session",
                "abnormal-exit",
                "cancel",
                "missing-reply",
                "stale-page-generation",
                "stale-broker-request",
                "duplicate-completion",
                "dependent-resource",
                "dependent-timeout",
                "pending-cancel",
                "renderer-crash",
                "host-crash",
                "shutdown-pending",
                "browser-crash-pending",
                "navigation-stale",
                "snapshot-stale",
                "element-stale",
                "broker-process-kill",
            ] {
                assert!(
                    BrokerFault::parse(label).is_ok(),
                    "unsupported label {label}"
                );
            }
            assert!(BrokerFault::parse("network-allow").is_err());
            assert!(BrokerFault::parse("CRASH").is_err());
            assert!(BrokerFault::Timeout.reply_deadline() < BROKER_REPLY_DEADLINE);
            assert!(BROKER_REPLY_DEADLINE < WATCHDOG);
            assert_eq!(BrokerFault::MissingIntercept.label(), "no-intercept");
            let canonical = [
                ("page-race", "stale-page-generation"),
                ("duplicate-parent", "stale-broker-request"),
                ("duplicate-late", "duplicate-completion"),
                ("dependent-drain", "dependent-resource"),
                ("cancel-pending", "pending-cancel"),
                ("renderer-crash-pending", "renderer-crash"),
                ("host-exit-pending", "host-crash"),
            ];
            for (alias, report_label) in canonical {
                assert_eq!(BrokerFault::parse(alias).unwrap().label(), report_label);
                assert!(BrokerFault::parse(alias).unwrap().is_phase_a());
            }
            assert!(!BrokerFault::StaleId.is_phase_a());
            assert!(!BrokerFault::Cancel.is_phase_a());
            assert!(BrokerFault::ShutdownPending.is_phase_a());
        }

        #[test]
        fn pending_renderer_failure_cannot_be_replaced_by_a_script_timeout() {
            assert!(BrokerFault::RendererCrashPending.awaits_actual_renderer_failure(true, false));
            assert!(!BrokerFault::RendererCrashPending.awaits_actual_renderer_failure(false, false));
            assert!(!BrokerFault::RendererCrashPending.awaits_actual_renderer_failure(true, true));
            for kind in [
                BrokerFault::None,
                BrokerFault::DependentDrain,
                BrokerFault::HostExitPending,
            ] {
                assert!(!kind.awaits_actual_renderer_failure(true, false));
            }
        }

        #[test]
        fn pre_document_cancel_and_shutdown_require_independent_os_ack() {
            assert!(BrokerFault::CancelPending.awaits_parent_os_browser_proof());
            assert!(BrokerFault::ShutdownPending.awaits_parent_os_browser_proof());
            assert!(BrokerFault::DependentTimeout.awaits_parent_os_browser_proof());
            for kind in [
                BrokerFault::None,
                BrokerFault::HostExitPending,
                BrokerFault::RendererCrashPending,
            ] {
                assert!(!kind.awaits_parent_os_browser_proof());
            }
        }

        #[test]
        fn real_dependent_fetch_timeout_has_short_deadline_and_is_phase_a_only() {
            let timeout = BrokerFault::parse("dependent-timeout").unwrap();
            assert_eq!(timeout.label(), "dependent-timeout");
            assert!(timeout.is_phase_a());
            assert_eq!(timeout.reply_deadline(), BROKER_FAULT_DEADLINE);
            assert!(timeout.reply_deadline() < BROKER_REPLY_DEADLINE);
            assert!(BrokerFault::None.reply_deadline() > timeout.reply_deadline());
        }

        #[test]
        fn grouped_native_races_are_recorded_as_real_phase_a_faults() {
            for label in [
                "renderer-fetch-cancel",
                "renderer-xhr-cancel",
                "page-close-pending",
                "session-close-pending",
                "navigation-stale",
                "snapshot-stale",
                "element-stale",
                "broker-process-kill",
                "multi-pending-shutdown",
            ] {
                let fault = BrokerFault::parse(label).unwrap();
                assert!(
                    fault.is_phase_a(),
                    "{label} must have a native phaseA report"
                );
                assert!(fault.grouped_dependent_action());
                assert!(fault.dependent_arm_stage().contains(label));
                assert!(fault.dependent_terminal_stage().contains(label));
                let phase = PhaseA::default();
                let stats = BrokerStats::default();
                stats.pending.store(2, Ordering::Release);
                phase.event(
                    fault.dependent_arm_event(),
                    stats.pending.load(Ordering::Acquire),
                );
                assert_eq!(phase.receipt(fault, &stats)["pendingAtTrigger"], 2);
            }
        }

        #[test]
        fn grouped_stale_and_broker_kill_remain_distinct_bounded_native_operations() {
            for fault in [
                BrokerFault::NavigationStale,
                BrokerFault::SnapshotStale,
                BrokerFault::ElementStale,
            ] {
                assert!(fault.grouped_stale());
                assert!(fault.grouped_dependent_action());
                assert!(fault.is_phase_a());
                assert_eq!(fault.reply_deadline(), BROKER_REPLY_DEADLINE);
            }
            assert!(!BrokerFault::NavigationStale.grouped_semantic());
            assert!(BrokerFault::SnapshotStale.grouped_semantic());
            assert!(BrokerFault::ElementStale.grouped_semantic());
            assert!(!BrokerFault::BrokerProcessKill.grouped_stale());
            assert!(BrokerFault::BrokerProcessKill.grouped_dependent_action());
            assert_eq!(
                BrokerFault::BrokerProcessKill.reply_deadline(),
                BROKER_FAULT_DEADLINE
            );
            assert_eq!(
                BrokerFault::BrokerProcessKill.dependent_terminal_event(),
                "broker-process-kill-native-action-completed"
            );
            assert_eq!(
                BrokerFault::SnapshotStale.dependent_terminal_event(),
                "late-old-session-or-element-rejected-after-invalidation"
            );
        }

        #[test]
        fn grouped_old_dom_element_requires_real_bounded_structural_snapshot() {
            let data = json!({
                "version":2,"visited":4,"truncated":false,"omittedFields":0,
                "elements":[
                    {"index":2,"role":"main","depth":0,"headingLevel":null},
                    {"index":3,"role":"button","depth":1,"headingLevel":null}
                ]
            });
            assert_eq!(grouped_old_button_from_native_dom(&data.to_string()), Ok(3));
            let mut forged = data.clone();
            forged["truncated"] = json!(true);
            assert!(grouped_old_button_from_native_dom(&forged.to_string()).is_err());
            forged = data.clone();
            forged["elements"][1]["name"] = json!("private unrecognizable password");
            assert!(grouped_old_button_from_native_dom(&forged.to_string()).is_err());
            forged = data.clone();
            forged["elements"][1]["index"] = json!(1);
            assert!(grouped_old_button_from_native_dom(&forged.to_string()).is_err());
            forged = data.clone();
            forged["elements"][1]["role"] = json!("link");
            assert!(grouped_old_button_from_native_dom(&forged.to_string()).is_err());
            assert!(!grouped_old_binding_is_stale(0, 3, 2));
            assert!(!grouped_old_binding_is_stale(1, 0, 2));
            assert!(!grouped_old_binding_is_stale(1, 3, 1));
            assert!(grouped_old_binding_is_stale(1, 3, 2));
            assert_eq!(
                authorize_grouped_old_action(BrokerFault::SnapshotStale, 1, 3, 2),
                Err("stale-snapshot")
            );
            assert_eq!(
                authorize_grouped_old_action(BrokerFault::ElementStale, 1, 3, 2),
                Err("stale-element")
            );
            assert_eq!(
                authorize_grouped_old_action(BrokerFault::ElementStale, 1, 3, 1),
                Ok(())
            );
            assert_eq!(
                authorize_grouped_old_action(BrokerFault::NavigationStale, 1, 3, 2),
                Err("grouped-action-binding-unavailable")
            );
        }

        #[test]
        fn grouped_real_helper_eof_is_not_conflated_with_a_timeout_or_fake_reply() {
            assert!(distinct_broker_writer_eof(&io::Error::from(
                io::ErrorKind::BrokenPipe
            )));
            assert!(distinct_broker_writer_eof(&io::Error::from(
                io::ErrorKind::UnexpectedEof
            )));
            assert!(distinct_broker_writer_eof(&io::Error::from_raw_os_error(
                109
            )));
            assert!(distinct_broker_writer_eof(&io::Error::from_raw_os_error(
                232
            )));
            assert!(!distinct_broker_writer_eof(&io::Error::from(
                io::ErrorKind::TimedOut
            )));
            assert!(!distinct_broker_writer_eof(&io::Error::from(
                io::ErrorKind::InvalidData
            )));
            assert!(!distinct_broker_writer_eof(&io::Error::from(
                io::ErrorKind::PermissionDenied
            )));
        }

        #[test]
        fn grouped_successor_mutation_evidence_needs_two_real_com_callbacks() {
            for script in [
                GROUPED_SUCCESSOR_MUTATION_ARM_JS,
                GROUPED_SUCCESSOR_READBACK_JS,
            ] {
                assert!(script.contains("about:blank"));
                for forbidden in [
                    ".innerHTML",
                    ".outerHTML",
                    ".innerText",
                    ".textContent",
                    ".value",
                    "getAttribute(",
                    "aria-label",
                    "document.cookie",
                    "localStorage",
                    "sessionStorage",
                    "fetch(",
                    "WebSocket(",
                    "XMLHttpRequest(",
                    "sendBeacon(",
                    "eval(",
                    "Function(",
                ] {
                    assert!(
                        !script.contains(forbidden),
                        "unsafe grouped script API: {forbidden}"
                    );
                }
            }
            assert!(GROUPED_SUCCESSOR_MUTATION_ARM_JS.contains("new MutationObserver"));
            assert!(GROUPED_SUCCESSOR_MUTATION_ARM_JS.contains("observer.observe(document"));
            assert!(GROUPED_SUCCESSOR_MUTATION_ARM_JS.contains("MutationCount += records.length"));
            assert!(GROUPED_SUCCESSOR_READBACK_JS.contains("takeRecords().length"));
            assert!(GROUPED_SUCCESSOR_READBACK_JS.contains("MutationCount +"));
            let phase = PhaseA::default();
            let stats = BrokerStats::default();
            let initial = phase.receipt(BrokerFault::SnapshotStale, &stats);
            assert_eq!(
                initial["successorPageMutationCount"],
                serde_json::Value::Null
            );
            assert_eq!(initial["semanticSnapshotObserved"], false);
            assert_eq!(initial["staleSnapshotRejected"], false);
            assert_eq!(initial["staleElementRejected"], false);
            // A mere DOM title event or same-epoch observation cannot
            // manufacture a zero-mutated successor or stale action rejection.
            phase
                .semantic_snapshot_observed
                .store(true, Ordering::Release);
            phase.old_semantic_generation.store(1, Ordering::Release);
            phase.old_button_index.store(3, Ordering::Release);
            let unproved = phase.receipt(BrokerFault::ElementStale, &stats);
            assert_eq!(
                unproved["successorPageMutationCount"],
                serde_json::Value::Null
            );
            assert_eq!(unproved["staleElementRejected"], false);
        }

        fn local_pipe() -> (File, File) {
            use windows_sys::Win32::System::Pipes::CreatePipe;
            let mut reader = null_mut();
            let mut writer = null_mut();
            let ok = unsafe { CreatePipe(&mut reader, &mut writer, null_mut(), 4096) };
            assert_ne!(ok, 0, "create test-owned anonymous pipe");
            (unsafe { File::from_raw_handle(reader.cast()) }, unsafe {
                File::from_raw_handle(writer.cast())
            })
        }

        #[test]
        fn bounded_reply_reader_drains_frames_larger_than_pipe_buffer() {
            let (mut reader, mut writer) = local_pipe();
            let data = vec![b'a'; 120 * 1024];
            let expected = data.clone();
            let producer = thread::spawn(move || broker_write_frame(&mut writer, &data));
            let actual = broker_read_frame(&mut reader, Duration::from_secs(4)).unwrap();
            assert_eq!(actual, expected);
            producer.join().unwrap().unwrap();
        }

        #[test]
        fn missing_reply_times_out_without_blocking_forever() {
            let (mut reader, writer) = local_pipe();
            let start = Instant::now();
            let error = broker_read_frame(&mut reader, Duration::from_millis(60)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(1));
            drop(writer);
        }

        #[test]
        fn closed_broker_reply_pipe_fails_before_deadline() {
            let (mut reader, writer) = local_pipe();
            drop(writer);
            let start = Instant::now();
            let error = broker_read_frame(&mut reader, Duration::from_secs(3)).unwrap_err();
            assert_ne!(error.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(1));
        }

        #[test]
        fn stale_session_and_stale_request_id_never_deliver_html() {
            let response = serde_json::to_vec(&json!({
                "version": 1, "session": NONCE, "requestId": 42,
                "status": 200, "contentType": "text/html",
                "bodyBase64": BASE64.encode(b"<html>synthetic</html>"),
            }))
            .unwrap();
            assert!(broker_reply(&response, NONCE, 42).is_ok());
            assert_eq!(
                broker_reply(&response, &format!("x{NONCE}"), 42).unwrap_err(),
                "broker reply session mismatch"
            );
            assert_eq!(
                broker_reply(&response, NONCE, 41).unwrap_err(),
                "broker reply requestId mismatch"
            );
        }

        #[test]
        fn response_counters_do_not_claim_com_completion_before_recording() {
            let stats = BrokerStats::default();
            assert_eq!(stats.last_synthetic_status(), None);
            assert_eq!(stats.answered.load(Ordering::Relaxed), 0);
            assert_eq!(stats.status_5xx.load(Ordering::Relaxed), 0);

            // The helper is called only after SetResponse AND Complete (or
            // synchronous SetResponse with no deferral) succeed in production.
            stats.note_com_response(&BrokerPayload {
                status: 200,
                content_type: "text/html".to_owned(),
                body: b"ok".to_vec(),
                synthetic: false,
                binding: None,
            });
            assert_eq!(stats.status_2xx.load(Ordering::Relaxed), 1);
            assert_eq!(stats.last_synthetic_status(), None);
            for code in [502u16, 503, 504] {
                stats.note_com_response(&BrokerPayload::denied(code));
                assert_eq!(stats.last_synthetic_status(), Some(code));
            }
            assert_eq!(stats.status_5xx.load(Ordering::Relaxed), 3);
            assert_eq!(stats.synthetic_502.load(Ordering::Relaxed), 1);
            assert_eq!(stats.synthetic_503.load(Ordering::Relaxed), 1);
            assert_eq!(stats.synthetic_504.load(Ordering::Relaxed), 1);
            // This pure helper never grants an implicit deferred answer.
            assert_eq!(stats.answered.load(Ordering::Relaxed), 0);
        }

        #[test]
        fn session_fault_or_new_page_revokes_late_valid_response() {
            assert!(!broker_reply_must_be_denied(false, false, 1, 1));
            assert!(broker_reply_must_be_denied(false, true, 1, 1));
            assert!(broker_reply_must_be_denied(false, false, 1, 2));
            // A synthetic 504 still completes the current request after a
            // pipe fault; it must not silently turn into a successful 200.
            assert!(!broker_reply_must_be_denied(true, true, 1, 1));
            assert!(broker_reply_must_be_denied(true, true, 1, 2));
        }

        #[test]
        fn phase_a_identity_binds_exact_session_request_url_and_generation() {
            let binding = BrokerBinding {
                request_id: 7,
                session: NONCE.into(),
                url: semantic_case_url(),
                page_generation: 1,
            };
            assert!(broker_binding_matches_values(
                7,
                NONCE,
                &semantic_case_url(),
                1,
                &binding
            ));
            assert!(!broker_binding_matches_values(
                8,
                NONCE,
                &semantic_case_url(),
                1,
                &binding
            ));
            assert!(!broker_binding_matches_values(
                7,
                "invalid-session",
                &semantic_case_url(),
                1,
                &binding
            ));
            assert!(!broker_binding_matches_values(
                7,
                NONCE,
                "http://127.0.0.1:1234/other",
                1,
                &binding
            ));
            assert!(!broker_binding_matches_values(
                7,
                NONCE,
                &semantic_case_url(),
                2,
                &binding
            ));
        }

        #[test]
        fn phase_a_replayed_parent_frame_is_detectable_without_second_request() {
            let (mut reader, mut writer) = local_pipe();
            let response = serde_json::to_vec(&json!({
                "version": 1, "session": NONCE, "requestId": 5,
                "status": 200, "contentType": "text/html",
                "bodyBase64": BASE64.encode(b"approved fixture")
            }))
            .unwrap();
            broker_write_frame(&mut writer, &response).unwrap();
            broker_write_frame(&mut writer, &response).unwrap();
            let first = broker_read_frame(&mut reader, Duration::from_millis(500)).unwrap();
            let unsolicited = broker_read_frame(&mut reader, Duration::from_millis(500)).unwrap();
            assert_eq!(first, unsolicited);
            assert_eq!(
                broker_reply(&first, NONCE, 5).unwrap().body,
                b"approved fixture"
            );
            assert!(broker_reply(&unsolicited, NONCE, 5).is_ok());
            // The worker's DuplicateParent branch rejects the second frame,
            // and returns a local synthetic 502 without installing either.
            assert_eq!(
                broker_reply(&unsolicited, NONCE, 6).unwrap_err(),
                "broker reply requestId mismatch"
            );
        }

        #[test]
        fn phase_a_static_event_report_is_bounded_and_no_user_values_escape() {
            let phase = PhaseA::default();
            let stats = BrokerStats::default();
            stats.pending.store(3, Ordering::Release);
            phase.event(
                "pending-cancel-before-reply",
                stats.pending.load(Ordering::Acquire),
            );
            for _ in 0..100 {
                phase.note("native-com-event");
            }
            phase.suppressed_late.store(1, Ordering::Release);
            let receipt = phase.receipt(BrokerFault::CancelPending, &stats);
            assert_eq!(receipt["scenario"], "pending-cancel");
            assert_eq!(receipt["triggered"], true);
            assert_eq!(receipt["pendingAtTrigger"], 3);
            assert_eq!(receipt["pendingAtExit"], 3);
            assert_eq!(receipt["completedResponseCount"], 0);
            assert_eq!(receipt["suppressedLateCount"], 1);
            assert!(receipt["events"].as_array().unwrap().len() <= 20);
            assert!(receipt["networkEgressVerified"].is_null());
        }

        #[test]
        fn phase_a_cancellation_ack_is_event_driven_and_parent_reply_never_replays() {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            let stats = BrokerStats::default();
            stats.pending.store(1, Ordering::Release);
            let phase = PhaseA::default();
            phase.event(
                "pending-cancel-before-reply",
                stats.pending.load(Ordering::Acquire),
            );
            stats.cancelled.fetch_add(1, Ordering::Release);
            // The real worker waits for a UI thread acknowledgment before
            // consuming parent reply bytes; this test needs no delay.
            ack_tx.send(()).unwrap();
            ack_rx.recv_timeout(Duration::from_millis(100)).unwrap();
            let response = BrokerPayload::denied(503);
            assert!(response.synthetic);
            assert!(response.binding.is_none());
            assert!(broker_reply_must_be_denied(false, true, 1, 1));
        }

        fn semantic_case_url() -> String {
            format!("http://127.0.0.1:1234/document/broker/{NONCE}")
        }

        fn semantic_case_title() -> String {
            format!("{RENDER_MARKER}{NONCE}")
        }

        fn semantic_case_json() -> serde_json::Value {
            let landmark = "Clack brokered WebView2";
            json!({
                "version": 1,
                "url": semantic_case_url(),
                "title": semantic_case_title(),
                "visited": 3,
                "textBytes": landmark.len(),
                "truncated": false,
                "elements": [{
                    "index": 1,
                    "role": "main",
                    "name": landmark
                }]
            })
        }

        #[test]
        fn semantic_script_is_fixed_and_bounds_traversal_before_emitting_json() {
            assert!(SEMANTIC_SNAPSHOT_JS.contains("maxVisits = 512"));
            assert!(SEMANTIC_SNAPSHOT_JS.contains("maxElements = 64"));
            assert!(SEMANTIC_SNAPSHOT_JS.contains("maxTextBytes = 32768"));
            assert!(SEMANTIC_SNAPSHOT_JS.contains("createTreeWalker"));
            for forbidden in [
                "innerHTML",
                "outerHTML",
                "innerText",
                "querySelectorAll",
                ".value",
                "document.cookie",
                "localStorage",
                "sessionStorage",
                "fetch(",
                "XMLHttpRequest",
            ] {
                assert!(
                    !SEMANTIC_SNAPSHOT_JS.contains(forbidden),
                    "unsafe script feature: {forbidden}"
                );
            }
            assert!(SEMANTIC_SNAPSHOT_JS.contains("['button','submit','reset','checkbox','radio']"));
        }

        #[test]
        fn semantic_snapshot_verified_against_native_session_source_and_epoch() {
            let raw = semantic_case_json().to_string();
            let proof =
                verify_semantic_snapshot(&raw, &semantic_case_url(), &semantic_case_title(), 1, 1)
                    .unwrap();
            assert!(proof.session_verified);
            assert_eq!(proof.session, NONCE);
            assert_eq!(proof.origin, "http://127.0.0.1:1234");
            assert_eq!(proof.page_generation, 1);
            assert_eq!(proof.snapshot_generation, 1);
            assert!(proof.observed_at_ms > 0);
            assert_eq!(proof.snapshot.elements[0].role, "main");
            assert_eq!(proof.redacted_labels, 0);
            assert!(!proof.snapshot.truncated);
        }

        #[test]
        fn semantic_snapshot_fails_closed_for_stale_or_spoofed_page() {
            let raw = semantic_case_json().to_string();
            assert_eq!(
                verify_semantic_snapshot(&raw, &semantic_case_url(), &semantic_case_title(), 1, 2,)
                    .unwrap_err(),
                "snapshot-page-stale"
            );
            assert_eq!(
                verify_semantic_snapshot(&raw, &semantic_case_url(), &semantic_case_title(), 0, 0,)
                    .unwrap_err(),
                "snapshot-page-stale"
            );
            assert!(verify_semantic_snapshot(
                &raw,
                "https://example.com/document/broker/other",
                &semantic_case_title(),
                1,
                1,
            )
            .is_err());
            assert!(
                verify_semantic_snapshot(&raw, &semantic_case_url(), "wrong-title", 1, 1,).is_err()
            );
            let mut spoofed = semantic_case_json();
            spoofed["url"] = json!("http://127.0.0.1:1234/other");
            assert!(verify_semantic_snapshot(
                &spoofed.to_string(),
                &semantic_case_url(),
                &semantic_case_title(),
                1,
                1,
            )
            .is_err());
        }

        #[test]
        fn semantic_snapshot_rejects_oversized_malformed_or_forged_fields() {
            let valid_url = semantic_case_url();
            let valid_title = semantic_case_title();
            let check = |value: &serde_json::Value| {
                verify_semantic_snapshot(&value.to_string(), &valid_url, &valid_title, 1, 1)
            };
            assert_eq!(
                verify_semantic_snapshot(
                    &"x".repeat(SEMANTIC_MAX_JSON_BYTES + 1),
                    &valid_url,
                    &valid_title,
                    1,
                    1,
                )
                .unwrap_err(),
                "snapshot-json-over-limit"
            );
            let mut invalid = semantic_case_json();
            invalid["visited"] = json!(SEMANTIC_MAX_VISITS + 1);
            assert!(check(&invalid).is_err());
            invalid = semantic_case_json();
            invalid["elements"][0]["name"] = json!("x".repeat(SEMANTIC_MAX_LABEL_CHARS + 1));
            invalid["textBytes"] = json!(SEMANTIC_MAX_LABEL_CHARS + 1);
            assert!(check(&invalid).is_err());
            invalid = semantic_case_json();
            invalid["elements"][0]["role"] = json!("script");
            assert!(check(&invalid).is_err());
            invalid = semantic_case_json();
            invalid["elements"][0]["index"] = json!(4);
            assert!(check(&invalid).is_err());
            invalid = semantic_case_json();
            invalid["textBytes"] = json!(SEMANTIC_MAX_TEXT_BYTES + 1);
            assert!(check(&invalid).is_err());
            invalid = semantic_case_json();
            invalid["rawHtml"] = json!("<script>not permitted</script>");
            assert!(check(&invalid).is_err());
            invalid = semantic_case_json();
            invalid["elements"] = json!([]);
            invalid["textBytes"] = json!(0);
            assert!(check(&invalid).is_err());
        }

        #[test]
        fn semantic_snapshot_redacts_bounded_auth_like_labels_before_reporting() {
            let mut value = semantic_case_json();
            let secret = "API_KEY=top-secret-should-not-be-reported";
            value["elements"] = json!([
                {"index":1,"role":"main","name":"Clack brokered WebView2"},
                {"index":2,"role":"label","name":secret}
            ]);
            value["textBytes"] = json!("Clack brokered WebView2".len() + secret.len());
            let proof = verify_semantic_snapshot(
                &value.to_string(),
                &semantic_case_url(),
                &semantic_case_title(),
                1,
                1,
            )
            .unwrap();
            assert_eq!(proof.redacted_labels, 1);
            assert_eq!(proof.snapshot.elements[1].name, "[redacted]");
            assert!(!serde_json::to_string(&proof)
                .unwrap()
                .contains("top-secret"));
            assert!(sensitive_semantic_label("Authorization: Bearer abc"));
            assert!(sensitive_semantic_label("session_token=qwerty"));
            assert!(!sensitive_semantic_label("Clack brokered WebView2"));
        }

        #[test]
        fn production_dom_parent_request_requires_exact_session_epoch_source_and_sequence() {
            let url = "https://example.test/approved-page";
            let source_id = production_dom_source_id(url).unwrap();
            let mut req = json!({
                "version": 2, "kind": "observe-dom", "session": NONCE,
                "observationId": 1, "pageGeneration": 3, "sourceId": source_id
            });
            let verify = |value: &serde_json::Value| {
                validate_dom_request(&value.to_string().into_bytes(), NONCE, 0, 3, url)
            };
            assert!(verify(&req).is_ok());
            req["session"] = json!("different");
            assert!(verify(&req).is_err());
            req["session"] = json!(NONCE);
            req["observationId"] = json!(2);
            assert!(verify(&req).is_err()); // skipped one-shot ID
            req["observationId"] = json!(1);
            req["pageGeneration"] = json!(4);
            assert_eq!(verify(&req).unwrap_err(), "observation-page-stale");
            req["pageGeneration"] = json!(3);
            req["sourceId"] = json!("0".repeat(64));
            assert_eq!(verify(&req).unwrap_err(), "observation-source-mismatch");
            req["sourceId"] = json!(source_id);
            req["unrequestedSelector"] = json!("input[type=password]");
            assert_eq!(verify(&req).unwrap_err(), "observation-request-invalid");
            req.as_object_mut().unwrap().remove("unrequestedSelector");
            req["version"] = json!(1);
            assert!(verify(&req).is_err());
        }

        #[test]
        fn production_dom_source_identity_rejects_query_fragment_or_credentials() {
            let accepted = "https://example.test/approved";
            let fingerprint = production_dom_source_id(accepted).unwrap();
            assert_eq!(fingerprint.len(), 64);
            assert!(fingerprint.bytes().all(|b| b.is_ascii_hexdigit()));
            for source in [
                "https://example.test/approved?secret=unknownValue",
                "https://example.test/approved?",
                "https://example.test/approved#token",
                "https://user:password@example.test/approved",
                "http://example.test/approved",
                "https://example.test:8443/approved",
            ] {
                assert!(
                    production_dom_source_id(source).is_err(),
                    "source: {source}"
                );
            }
            assert!(!fingerprint.contains("example.test"));
            assert!(!fingerprint.contains("unknownValue"));
        }

        #[test]
        fn production_dom_script_cannot_read_page_strings_or_initiate_network() {
            assert!(PRODUCTION_DOM_JS.contains("createTreeWalker"));
            assert!(PRODUCTION_DOM_JS.contains("result.visited < 256"));
            assert!(PRODUCTION_DOM_JS.contains("result.elements.length === 48"));
            assert!(PRODUCTION_DOM_JS.contains("node.isContentEditable"));
            assert!(PRODUCTION_DOM_JS.contains("node = walker.nextSibling()"));
            assert!(PRODUCTION_DOM_JS.contains("node.control.type"));
            assert!(PRODUCTION_DOM_JS.contains("node.getClientRects().length > 0"));
            assert!(PRODUCTION_DOM_JS.contains("node.matches(':disabled')"));
            assert!(PRODUCTION_DOM_JS.contains("!!node.required"));
            assert!(PRODUCTION_DOM_JS.contains("!!node.checked"));
            assert!(PRODUCTION_DOM_JS.contains("!!node.selected"));
            assert!(PRODUCTION_DOM_JS.contains("node.ariaExpanded === 'true'"));
            assert!(PRODUCTION_DOM_JS.contains("node.ariaExpanded === 'false'"));
            assert!(PRODUCTION_DOM_JS.contains("controlType === 'checkbox' ? 'checkbox'"));
            assert!(PRODUCTION_DOM_JS.contains("controlType === 'radio' ? 'radio'"));
            assert!(PRODUCTION_DOM_JS.contains("TEXTAREA: 'textbox'"));
            let allowlist = PRODUCTION_DOM_JS
                .split("const inputTypes = Object.freeze({")
                .nth(1)
                .unwrap()
                .split("});")
                .next()
                .unwrap();
            for permitted in [
                "text", "email", "tel", "search", "number", "checkbox", "radio", "button",
                "submit", "reset", "date", "time", "month", "week", "color", "range",
            ] {
                assert!(allowlist.contains(&format!("{permitted}: true")));
            }
            for sensitive in ["password:", "hidden:", "file:", "url:", "datetime-local:"] {
                assert!(
                    !allowlist.contains(sensitive),
                    "sensitive/nonclosed control {sensitive}"
                );
            }
            for forbidden in [
                ".textContent",
                ".innerHTML",
                ".outerHTML",
                ".innerText",
                ".nodeValue",
                ".value",
                "getAttribute(",
                "aria-label",
                "document.title",
                "location.href",
                "document.URL",
                "document.cookie",
                ".href",
                ".src",
                ".alt",
                "localStorage",
                "sessionStorage",
                "fetch(",
                "WebSocket(",
                "XMLHttpRequest(",
                "sendBeacon(",
                "eval(",
                "Function(",
                "querySelector(",
            ] {
                assert!(
                    !PRODUCTION_DOM_JS.contains(forbidden),
                    "fixed structural probe contains forbidden API: {forbidden}"
                );
            }
        }

        fn production_dom_case() -> serde_json::Value {
            json!({
                "version": 2, "visited": 4, "truncated": true,
                "omittedFields": 1,
                "elements": [
                    {"index":1,"role":"main","depth":0,"headingLevel":null},
                    {"index":2,"role":"heading","depth":1,"headingLevel":2},
                    {"index":4,"role":"button","depth":2,"headingLevel":null}
                ]
            })
        }

        fn native_dom_recheck_case() -> (NativeDomIdentity, serde_json::Value) {
            let mut identity = NativeDomIdentity::default();
            identity.invalidate(1, 7);
            identity
                .bind(&NativeDomObservation {
                    snapshot: verify_production_dom(&production_dom_case().to_string()).unwrap(),
                    root_object_id: r#"{"injectedScriptId":1,"id":11}"#.into(),
                })
                .unwrap();
            let request = json!({
                "version": 2, "kind": "recheck-element", "session": NONCE,
                "checkSequence": 1, "observationId": 1, "pageGeneration": 7,
                "sourceId": production_dom_source_id("https://example.test/").unwrap(),
                "index": 4, "ordinal": 2
            });
            (identity, request)
        }

        fn native_dom_control_case() -> NativeDomIdentity {
            let snapshot = json!({
                "version":2,"visited":8,"truncated":false,"omittedFields":0,
                "elements":[
                    {"index":1,"role":"main","depth":0,"headingLevel":null,"visible":true,"enabled":true},
                    {"index":2,"role":"input","depth":1,"headingLevel":null,"visible":true,"enabled":true,"controlType":"text"},
                    {"index":3,"role":"checkbox","depth":1,"headingLevel":null,"visible":true,"enabled":true,"controlType":"checkbox","checked":false},
                    {"index":4,"role":"select","depth":1,"headingLevel":null,"visible":true,"enabled":true,"controlType":"select"},
                    {"index":5,"role":"option","depth":2,"headingLevel":null,"visible":false,"enabled":true,"selected":false},
                    {"index":6,"role":"paragraph","depth":1,"headingLevel":null,"visible":true,"enabled":true},
                    {"index":7,"role":"textbox","depth":1,"headingLevel":null,"visible":true,"enabled":true,"controlType":"textarea"},
                    {"index":8,"role":"input","depth":1,"headingLevel":null,"visible":true,"enabled":true,"controlType":"number"}
                ]
            });
            let mut identity = NativeDomIdentity::default();
            identity.invalidate(1, 7);
            identity
                .bind(&NativeDomObservation {
                    snapshot: verify_production_dom(&snapshot.to_string()).unwrap(),
                    root_object_id: r#"{"injectedScriptId":1,"id":11}"#.into(),
                })
                .unwrap();
            identity
        }

        fn native_dom_submit_case() -> (NativeDomIdentity, serde_json::Value) {
            let snapshot = json!({
                "version":2,"visited":6,"truncated":false,"omittedFields":0,
                "elements":[
                    {"index":1,"role":"main","depth":0,"headingLevel":null,"visible":true,"enabled":true},
                    {"index":2,"role":"form","depth":1,"headingLevel":null,"visible":true,"enabled":true},
                    {"index":3,"role":"button","depth":2,"headingLevel":null,"visible":true,"enabled":true,"controlType":"submit"},
                    {"index":4,"role":"input","depth":2,"headingLevel":null,"visible":true,"enabled":true,"controlType":"submit"},
                    {"index":5,"role":"button","depth":2,"headingLevel":null,"visible":true,"enabled":true,"controlType":"reset"},
                    {"index":6,"role":"input","depth":2,"headingLevel":null,"visible":true,"enabled":true,"controlType":"text"}
                ]
            });
            let mut identity = NativeDomIdentity::default();
            identity.invalidate(1, 7);
            identity
                .bind(&NativeDomObservation {
                    snapshot: verify_production_dom(&snapshot.to_string()).unwrap(),
                    root_object_id: r#"{"injectedScriptId":1,"id":11}"#.into(),
                })
                .unwrap();
            let request = json!({
                "version":2,"kind":"act-element","session":NONCE,
                "checkSequence":1,"observationId":1,"pageGeneration":7,
                "sourceId":production_dom_source_id("https://example.test/").unwrap(),
                "index":3,"ordinal":2,"action":"submit",
                "approvalId":"c".repeat(48),
                "formIndex":2,"formOrdinal":1,
                "payloadSha256":format!("{:x}",Sha256::digest(b"submit:2:1"))
            });
            (identity, request)
        }

        #[test]
        fn production_exact_submit_requires_separate_original_form_witness() {
            let (mut identity, wire) = native_dom_submit_case();
            let (request, reference) = validate_dom_action_request(
                wire.to_string().as_bytes(),
                NONCE,
                0,
                1,
                7,
                "https://example.test/",
                &identity,
            )
            .unwrap();
            let submitter = reference.unwrap();
            let form = identity.reference_at(2, 1).unwrap();
            assert!(identity.may_submit(&submitter, &form));
            assert!(identity.may_submit(&identity.reference_at(4, 3).unwrap(), &form));
            assert!(
                !identity.may_submit(&identity.reference_at(5, 4).unwrap(), &form),
                "reset button must never be promoted to submit"
            );
            assert!(
                !identity.may_submit(&identity.reference_at(6, 5).unwrap(), &form),
                "text input must never become a submitter"
            );
            assert!(
                !identity.may_submit(&submitter, &identity.reference_at(4, 3).unwrap()),
                "a second button is not an original FORM witness"
            );
            assert!(!identity.may_submit(&submitter, &submitter));
            assert_eq!(
                validated_dom_action_payload_digest(&request)
                    .unwrap()
                    .as_deref(),
                request.payload_sha256.as_deref()
            );
            let reply = serde_json::to_value(ChildDomActionReply {
                version: 2,
                kind: "element-action",
                session: &request.session,
                check_sequence: request.check_sequence,
                observation_id: request.observation_id,
                page_generation: request.page_generation,
                source_id: &request.source_id,
                index: request.index,
                ordinal: request.ordinal,
                action: &request.action,
                approval_id: &request.approval_id,
                state: "DENIED_TARGET",
                stale_reason: None,
                target_url_sha256: None,
                payload_sha256: request.payload_sha256.as_deref(),
            })
            .unwrap();
            assert_eq!(reply["action"], "submit");
            assert_eq!(reply["state"], "DENIED_TARGET");
            assert_eq!(reply["payloadSha256"], wire["payloadSha256"]);
            for forbidden in [
                "targetUrlSha256",
                "formIndex",
                "formOrdinal",
                "objectId",
                "submitterValue",
            ] {
                assert!(!reply.as_object().unwrap().contains_key(forbidden));
            }
            identity.invalidate(2, 7);
            assert!(
                identity.reference_at(2, 1).is_err(),
                "new observation must revoke original form and submitter"
            );
        }

        #[test]
        fn production_exact_submit_wire_rejects_forged_form_or_sibling_payloads() {
            let (identity, valid) = native_dom_submit_case();
            let validate = |value: &serde_json::Value, last: u64| {
                validate_dom_action_request(
                    value.to_string().as_bytes(),
                    NONCE,
                    last,
                    1,
                    7,
                    "https://example.test/",
                    &identity,
                )
            };
            assert!(validate(&valid, 0).is_ok());
            assert!(validate(&valid, 1).is_err(), "replayed check sequence");
            for (key, value) in [
                ("formIndex", json!(0)),
                ("formIndex", json!(257)),
                ("formIndex", json!(3)),
                ("formOrdinal", json!(48)),
                ("formOrdinal", json!(2)),
                ("formOrdinal", json!(null)),
                ("formIndex", json!(null)),
                ("payloadSha256", json!("0".repeat(64))),
                ("payloadSha256", json!(null)),
                ("approvalId", json!("forged")),
                ("session", json!("wrong")),
                ("checkSequence", json!(2)),
                ("index", json!(99)),
            ] {
                let mut tampered = valid.clone();
                tampered[key] = value;
                assert!(validate(&tampered, 0).is_err(), "forgery {key}");
            }
            // Recomputing a syntactically valid digest is not authority to
            // substitute an existing but non-FORM node or a different original
            // submitter. The parser must reject both retained identities
            // before any host COM call, not merely rely on the payload hash.
            for (index, ordinal) in [(2, 2), (3, 2), (4, 3), (5, 4)] {
                let mut wrong_form = valid.clone();
                wrong_form["formIndex"] = json!(index);
                wrong_form["formOrdinal"] = json!(ordinal);
                wrong_form["payloadSha256"] = json!(format!(
                    "{:x}",
                    Sha256::digest(format!("submit:{index}:{ordinal}").as_bytes())
                ));
                assert!(
                    validate(&wrong_form, 0).is_err(),
                    "validly hashed non-FORM retained node {index} must be denied"
                );
            }
            for (index, ordinal) in [(2, 1), (5, 4), (6, 5)] {
                let mut wrong_submitter = valid.clone();
                wrong_submitter["index"] = json!(index);
                wrong_submitter["ordinal"] = json!(ordinal);
                assert!(
                    validate(&wrong_submitter, 0).is_err(),
                    "original non-submit node {index} must not become a submitter"
                );
            }
            let mut stale_identity = native_dom_submit_case().0;
            stale_identity.invalidate(2, 7);
            assert!(
                validate_dom_action_request(
                    valid.to_string().as_bytes(),
                    NONCE,
                    0,
                    1,
                    7,
                    "https://example.test/",
                    &stale_identity
                )
                .is_err(),
                "fresh-looking indices must not resurrect a revoked observation"
            );
            for disallowed in ["text", "optionIndex", "optionOrdinal", "deltaY"] {
                for extra in [json!(null), json!(120), json!("forbidden")] {
                    let mut tampered = valid.clone();
                    tampered[disallowed] = extra;
                    assert!(
                        validate(&tampered, 0).is_err(),
                        "extraneous {disallowed} must be rejected even when null"
                    );
                }
            }
            let mut selector = valid.clone();
            selector["selector"] = json!("#submit");
            assert!(validate(&selector, 0).is_err());
            let mut old_click = valid.clone();
            old_click["action"] = json!("click");
            old_click.as_object_mut().unwrap().remove("payloadSha256");
            assert!(
                validate(&old_click, 0).is_err(),
                "submit form witness must not be smuggled into existing click"
            );
            assert!(validate_dom_action_request(
                &vec![b'x'; 1025],
                NONCE,
                0,
                1,
                7,
                "https://example.test/",
                &identity,
            )
            .is_err());
        }

        #[test]
        fn production_exact_submit_fixed_probe_is_validation_only_no_network_effect() {
            let probe = DOM_EXACT_SUBMIT_JS;
            assert!(probe.starts_with("function(slot, action, text, formSlot, deltaY)"));
            assert!(probe.contains("const node = this.nodes[slot]"));
            assert!(probe.contains("const form = this.nodes[formSlot]"));
            assert!(probe.contains("node.form !== form"));
            assert!(probe.contains("this.observer.takeRecords().length"));
            assert!(probe.contains("form.method !== 'get'"));
            assert!(probe.contains("form.enctype !== 'application/x-www-form-urlencoded'"));
            assert!(probe.contains("form.target.toLowerCase() !== '_self'"));
            assert!(probe.contains("form.elements.length !== 1"));
            assert!(probe.contains("form.elements[0] !== node"));
            assert!(probe.contains("node.name !== ''"));
            assert!(probe.contains("destination.origin !== source.origin"));
            assert!(probe.contains("destination.port !== ''"));
            assert!(probe.contains("targetHref.includes('?')"));
            assert!(probe.contains("targetHref.includes('#')"));
            for action_escape in [
                "form.requestSubmit(",
                "form.submit(",
                "node.click(",
                "document.createElement",
                "querySelector",
                "getElementById",
                "eval(",
                "fetch(",
                "XMLHttpRequest",
                "sendBeacon",
                "navigator.sendBeacon",
                "dispatchEvent",
                "return {dispatched:true}",
            ] {
                assert!(
                    !probe.contains(action_escape),
                    "submit probe must not dispatch: {action_escape}"
                );
            }
            assert!(probe.ends_with("return {dispatched:false};\n    }"));
            // Git's Windows checkout can represent the exact same source
            // with CRLF, whereas this structural safety assertion uses LF.
            // Normalize line endings for the assertion, not executable JS.
            let source = include_str!("clack-browser-host.rs").replace("\r\n", "\n");
            assert!(source.contains(
                "if action == \"submit\" {\n                                DOM_EXACT_SUBMIT_JS"
            ));
            assert!(source
                .contains("Ok((true, _, _)) if request.action == \"submit\" => (\"UNKNOWN\", None, None)"));
            assert!(source.contains(
                "Ok((false, _, _)) if request.action == \"submit\" =>"
            ));
        }

        #[test]
        fn native_original_form_capture_is_read_only_bounded_and_private() {
            let script = DOM_EXACT_FORM_CAPTURE_JS;
            for retained in [
                "this.nodes[slot]",
                "this.nodes[formSlot]",
                "node.form !== form",
                "this.observer.takeRecords().length",
                "form.method !== 'post'",
                "form.enctype !== 'application/x-www-form-urlencoded'",
                "['hidden', 'text', 'search', 'email', 'tel', 'url', 'checkbox', 'radio']",
                "tag === 'TEXTAREA'",
                "tag === 'SELECT'",
                "control.matches(':disabled')",
                "!control.checked",
                "params.append(control.name, value)",
                "value.replace(/\\r\\n|\\r|\\n/g, '\\r\\n')",
                "seenSubmitter = true",
                "control.form !== form",
                "option.ownerDocument !== document",
                "document.characterSet.toLowerCase() !== 'utf-8'",
                "destination.origin !== source.origin",
                "form.elements.length > 17",
            ] {
                assert!(
                    script.contains(retained),
                    "missing form safety bound {retained}"
                );
            }
            for dangerous in [
                "querySelector",
                "getElementById",
                "requestSubmit(",
                "form.submit(",
                "node.click(",
                "fetch(",
                "XMLHttpRequest",
                "sendBeacon",
                "document.cookie",
                "localStorage",
                "innerHTML",
                "outerHTML",
            ] {
                assert!(
                    !script.contains(dangerous),
                    "capture cannot dispatch {dangerous}"
                );
            }
            let good = json!({"result":{"type":"object","value":{
                "method":"POST", "encoding":"application/x-www-form-urlencoded",
                "destination":"https://example.org/case/abc/form",
                "body":"nonce=abc&commit=once"
            }}});
            assert_eq!(
                parse_dom_form_capture_response(&good.to_string()),
                Ok(Some((
                    "https://example.org/case/abc/form".into(),
                    "nonce=abc&commit=once".into()
                )))
            );
            assert_eq!(
                parse_dom_form_capture_response(
                    &json!({"result":{"type":"object","value":null}}).to_string()
                ),
                Ok(None)
            );
            for (field, wrong) in [
                ("method", json!("GET")),
                ("encoding", json!("multipart/form-data")),
                ("destination", json!("https://example.org:444/form")),
                ("body", json!("a".repeat(2049))),
            ] {
                let mut forged = good.clone();
                forged["result"]["value"][field] = wrong;
                assert!(parse_dom_form_capture_response(&forged.to_string()).is_err());
            }
            let mut forged = good;
            forged["result"]["value"]["secret"] = json!("data");
            assert!(parse_dom_form_capture_response(&forged.to_string()).is_err());
        }

        #[test]
        fn native_png_screenshot_from_actual_cdp_shape_is_bounded_crc_checked_and_secret_free() {
            const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
            let input = json!({"data":PNG}).to_string();
            let (encoded, hash, width, height) = parse_native_screenshot_cdp(&input).unwrap();
            assert_eq!((width, height), (1, 1));
            assert_eq!(encoded, PNG);
            assert_eq!(
                hash,
                format!("{:x}", Sha256::digest(BASE64.decode(PNG).unwrap()))
            );
            assert!(!input.contains("password"));
            for forged in [
                json!({"data":PNG, "secret":"forbidden"}),
                json!({"data":""}),
                json!({"data":"not base64"}),
                json!({"error":{"message":"token"}}),
                json!({"data":"A".repeat(90 * 1024 + 1)}),
            ] {
                assert!(parse_native_screenshot_cdp(&forged.to_string()).is_err());
            }
            let mut bad_png = BASE64.decode(PNG).unwrap();
            bad_png[24] = 16; // attempt to reinterpret PNG bit-depth without CRC update
            assert!(screenshot_png_bounds(&bad_png).is_err());
            let mut corrupt_crc = BASE64.decode(PNG).unwrap();
            corrupt_crc[50] ^= 1;
            assert!(screenshot_png_bounds(&corrupt_crc).is_err());
            let declaration = include_str!("clack-browser-host.rs");
            assert!(declaration.contains("\"Page.captureScreenshot\""));
            assert!(declaration.contains("\"captureBeyondViewport\": false"));
            let unsupported_pdf_operation = ["Page.", "printToPDF"].concat();
            assert!(!declaration.contains(&unsupported_pdf_operation));
        }

        fn native_dom_control_request(action: &str, index: u32) -> serde_json::Value {
            let mut value = json!({
                "version":2,"kind":"act-element","session":NONCE,
                "checkSequence":1,"observationId":1,"pageGeneration":7,
                "sourceId":production_dom_source_id("https://example.test/").unwrap(),
                "index":index,"ordinal":index-1,
                "action":action,"approvalId":"b".repeat(48)
            });
            let canonical = match action {
                "type" => {
                    value["text"] = json!("Héllo");
                    "type\0Héllo".to_owned()
                }
                "clear" => "clear".to_owned(),
                "check" => "check".to_owned(),
                "uncheck" => "uncheck".to_owned(),
                "select" => {
                    value["optionIndex"] = json!(5);
                    value["optionOrdinal"] = json!(4);
                    "select:5:4".to_owned()
                }
                "scroll" => {
                    value["deltaY"] = json!(-120);
                    "scroll:-120".to_owned()
                }
                other => panic!("unknown test action {other}"),
            };
            value["payloadSha256"] = json!(format!("{:x}", Sha256::digest(canonical.as_bytes())));
            value
        }

        #[test]
        fn production_exact_control_actions_bind_original_roles_options_and_payload_hashes() {
            let identity = native_dom_control_case();
            for (action, index) in [
                ("type", 2),
                ("clear", 7),
                ("select", 4),
                ("check", 3),
                ("uncheck", 3),
                ("scroll", 6),
            ] {
                let value = native_dom_control_request(action, index);
                let (request, reference) = validate_dom_action_request(
                    value.to_string().as_bytes(),
                    NONCE,
                    0,
                    1,
                    7,
                    "https://example.test/",
                    &identity,
                )
                .unwrap();
                let reference = reference.expect("same retained observation");
                let option = if action == "select" {
                    Some(identity.reference_at(5, 4).unwrap())
                } else {
                    None
                };
                assert!(identity.may_control(action, &reference, option.as_ref()));
                assert_eq!(
                    validated_dom_action_payload_digest(&request)
                        .unwrap()
                        .as_deref(),
                    request.payload_sha256.as_deref()
                );
                let reply = serde_json::to_value(ChildDomActionReply {
                    version: 2,
                    kind: "element-action",
                    session: &request.session,
                    check_sequence: request.check_sequence,
                    observation_id: request.observation_id,
                    page_generation: request.page_generation,
                    source_id: &request.source_id,
                    index: request.index,
                    ordinal: request.ordinal,
                    action: &request.action,
                    approval_id: &request.approval_id,
                    state: "DISPATCHED",
                    stale_reason: None,
                    target_url_sha256: None,
                    payload_sha256: request.payload_sha256.as_deref(),
                })
                .unwrap();
                assert_eq!(reply["action"], action);
                assert_eq!(reply["state"], "DISPATCHED");
                assert_eq!(reply["payloadSha256"], value["payloadSha256"]);
                assert!(reply.get("targetUrlSha256").is_none());
                let encoded = reply.to_string();
                for forbidden in [
                    "Héllo",
                    "injectedScriptId",
                    "objectId",
                    "selector",
                    "optionValue",
                ] {
                    assert!(!encoded.contains(forbidden), "secret exposure: {forbidden}");
                }
            }
            // Exact option identity in the same retained observation is
            // necessary but not sufficient: only the matching select can use it.
            let option = identity.reference_at(5, 4).unwrap();
            assert!(!identity.may_control(
                "select",
                &identity.reference(2).unwrap(),
                Some(&option)
            ));
            assert!(!identity.may_control("type", &identity.reference(8).unwrap(), None));
            assert!(!identity.may_control("check", &identity.reference(2).unwrap(), None));
            assert!(!identity.may_control("scroll", &identity.reference(5).unwrap(), None));
            assert!(!identity.may_control("select", &identity.reference(4).unwrap(), None));
        }

        #[test]
        fn production_exact_control_actions_reject_forged_payloads_and_replays() {
            let identity = native_dom_control_case();
            let validate = |r: &serde_json::Value, last: u64| {
                validate_dom_action_request(
                    r.to_string().as_bytes(),
                    NONCE,
                    last,
                    1,
                    7,
                    "https://example.test/",
                    &identity,
                )
            };
            for action in ["type", "clear", "select", "check", "uncheck", "scroll"] {
                let good = native_dom_control_request(action, 2);
                assert!(validate(&good, 0).is_ok(), "valid {action}");
                assert!(validate(&good, 1).is_err(), "sequence replay: {action}");
                let mut bad = good.clone();
                bad["payloadSha256"] = json!("0".repeat(64));
                assert!(validate(&bad, 0).is_err(), "forged digest: {action}");
                let mut missing = good.clone();
                missing.as_object_mut().unwrap().remove("payloadSha256");
                assert!(validate(&missing, 0).is_err(), "missing digest: {action}");
                let mut extra = good.clone();
                extra["selector"] = json!("#secret");
                assert!(validate(&extra, 0).is_err(), "forged selector: {action}");
                let mut duplicate = good.clone();
                duplicate["value"] = json!("forbidden");
                assert!(
                    validate(&duplicate, 0).is_err(),
                    "page value field: {action}"
                );
            }
            for (mut bad, why) in [
                (native_dom_control_request("clear", 2), "clear with text"),
                (native_dom_control_request("check", 3), "check with delta"),
                (native_dom_control_request("select", 4), "select with text"),
                (
                    native_dom_control_request("scroll", 6),
                    "scroll with option",
                ),
            ] {
                match why {
                    "clear with text" => bad["text"] = json!("injection"),
                    "check with delta" => bad["deltaY"] = json!(120),
                    "select with text" => bad["text"] = json!("injection"),
                    _ => bad["optionIndex"] = json!(5),
                }
                assert!(validate(&bad, 0).is_err(), "unexpected extra: {why}");
            }
            let mut type_req = native_dom_control_request("type", 2);
            for text in [
                "".to_owned(),
                "a".repeat(257),
                "a\nb".to_owned(),
                "ab\u{202e}cd".to_owned(),
                "a\u{061c}b".to_owned(),
            ] {
                type_req["text"] = json!(text);
                assert!(validate(&type_req, 0).is_err());
            }
            let mut select = native_dom_control_request("select", 4);
            select["optionOrdinal"] = json!(45);
            assert!(
                validate(&select, 0).is_err(),
                "digest must bind option ordinal"
            );
            let mut scroll = native_dom_control_request("scroll", 6);
            for delta in [0, 1, -240, 240, i32::MAX] {
                scroll["deltaY"] = json!(delta);
                assert!(
                    validate(&scroll, 0).is_err(),
                    "delta {delta} must be denied"
                );
            }
            let mut untrusted = native_dom_control_request("type", 2);
            untrusted["approvalId"] = json!("deadbeef");
            assert!(validate(&untrusted, 0).is_err());

            let mut used = HashSet::new();
            assert!(consume_dom_approval_id(&mut used, &"a".repeat(48)).is_ok());
            assert!(consume_dom_approval_id(&mut used, &"a".repeat(48)).is_err());
            assert!(consume_dom_approval_id(&mut used, &"b".repeat(48)).is_ok());
            for i in 0..PRODUCTION_DOM_MAX_CHECKS {
                used.insert(format!("{i:048x}"));
            }
            assert!(consume_dom_approval_id(&mut used, &"c".repeat(48)).is_err());
        }

        #[test]
        fn production_exact_control_native_function_reuses_retained_nodes_and_is_bounded() {
            let fixed = DOM_EXACT_CONTROL_ACTION_JS;
            assert!(fixed.starts_with("function(slot, action, text, optionSlot, deltaY)"));
            assert!(fixed.contains("this.observer.takeRecords().length"));
            assert!(fixed.contains("if (this.state.changed || this.state.mutated) return {dispatched:false}"));
            assert!(fixed.contains("const node = this.nodes[slot]"));
            assert!(fixed.contains("const option = this.nodes[optionSlot]"));
            assert!(fixed.contains("option.parentElement !== node"));
            assert!(fixed.contains("option.isConnected"));
            assert!(fixed.contains("node.ownerDocument !== document"));
            assert!(fixed.contains("this.state.changed = true;"));
            assert!(fixed.contains("option.selected = true"));
            assert!(fixed.contains("node.value = action === 'clear' ? '' : text"));
            assert!(fixed.contains("node.checked = action === 'check'"));
            assert!(fixed.contains("node.scrollBy(0, deltaY)"));
            for forbidden in [
                "querySelector",
                "getElementById",
                "getAttribute",
                "outerHTML",
                "innerHTML",
                "textContent",
                "document.cookie",
                "localStorage",
                "eval(",
                "new Function",
                "fetch(",
                "XMLHttpRequest",
                "closest(",
                "insertAdjacentHTML",
            ] {
                assert!(
                    !fixed.contains(forbidden),
                    "unsafe native action: {forbidden}"
                );
            }
            assert!(!PRODUCTION_DOM_JS.contains("node.value"));
            assert!(!DOM_CAPTURE_READ_JS.contains("node.value"));
        }

        #[test]
        fn production_exact_control_com_ack_is_closed_boolean_not_page_data() {
            for accepted in [true, false] {
                let response = if accepted {
                    json!({"result":{"type":"object","value":{"dispatched":true,"observed":true}}})
                } else {
                    json!({"result":{"type":"object","value":{"dispatched":false}}})
                };
                assert_eq!(
                    parse_dom_control_action_response(&response.to_string()),
                    Ok(accepted)
                );
            }
            for invalid in [
                json!({"result":{"type":"object","value":{"dispatched":true}}}),
                json!({"result":{"type":"object","value":{"dispatched":true,"observed":false}}}),
                json!({"result":{"type":"object","value":{"dispatched":false,"observed":true}}}),
                json!({"result":{"type":"object","value":{"dispatched":true,"text":"secret"}}}),
                json!({"result":{"type":"boolean","value":true}}),
                json!({"result":{"type":"object","objectId":"abc","value":{"dispatched":true}}}),
                json!({"result":{"type":"object","value":{"dispatched":"yes"}}}),
                json!({"result":{"type":"object","value":{"dispatched":true}},
                    "exceptionDetails":{"text":"secret"}}),
                json!({"result":{"type":"object","value":{"dispatched":true,"value":"secret"}}}),
                json!({"result":{"type":"object","value":{"dispatched":true,"observed":true,"value":"secret"}}}),
            ] {
                assert!(parse_dom_control_action_response(&invalid.to_string()).is_err());
            }
            assert!(parse_dom_control_action_response("{").is_err());
            assert!(parse_dom_control_action_response(&"x".repeat(2049)).is_err());
            for exact_readback in [
                "node.value === (action === 'clear' ? '' : text)",
                "option.selected && node.value === option.value",
                "node.checked === (action === 'check')",
                "node.scrollTop > before : node.scrollTop < before",
            ] {
                assert!(DOM_EXACT_CONTROL_ACTION_JS.contains(exact_readback));
            }
            assert!(!DOM_EXACT_CONTROL_ACTION_JS.contains("return {dispatched:true};"));
            let second = DOM_EXACT_CONTROL_POSTCONDITION_JS;
            for identity in [
                "this.nodes[slot]",
                "node.ownerDocument !== document",
                "this.observer.takeRecords().length",
                "option.parentElement === node",
                "node.value === (action === 'clear' ? '' : text)",
                "node.checked === (action === 'check')",
                "this.state.scrollBefore",
            ] {
                assert!(
                    second.contains(identity),
                    "missing second COM retained-node bound {identity}"
                );
            }
            for forbidden in [
                "querySelector",
                "getElementById",
                "createElement",
                "fetch(",
                "XMLHttpRequest",
                "sendBeacon",
                "node.click(",
                "requestSubmit(",
                "dispatchEvent",
                "document.cookie",
                "localStorage",
                "outerHTML",
            ] {
                assert!(
                    !second.contains(forbidden),
                    "postcondition cannot mutate {forbidden}"
                );
            }
            assert_eq!(
                parse_dom_control_postcondition_response(
                    r#"{"result":{"type":"boolean","value":true}}"#,
                ),
                Ok(true)
            );
            for forged in [
                r#"{"result":{"type":"boolean","value":false}}"#,
                r#"{"result":{"type":"object","value":{"verified":true}}}"#,
                r#"{"result":{"type":"boolean","value":true,"objectId":"other"}}"#,
                r#"{"result":{"type":"boolean","value":true},"extra":"leak"}"#,
                r#"{"result":{"type":"boolean","value":true},"exceptionDetails":{"text":"secret"}}"#,
            ] {
                assert!(parse_dom_control_postcondition_response(forged).is_err());
            }
            let source = include_str!("clack-browser-host.rs");
            assert!(source
                .contains("match remote.and_then(|raw| parse_dom_control_action_response(&raw))"));
            assert!(source.contains("Box::new(move |second| {"));
            assert!(source.contains("parse_dom_control_postcondition_response(&raw)"));
        }

        #[test]
        fn production_exact_click_is_one_shot_closed_and_rejects_forged_authority() {
            let mut snapshot = production_dom_case();
            snapshot["elements"][2]["role"] = json!("link");
            snapshot["elements"][2]["visible"] = json!(true);
            snapshot["elements"][2]["enabled"] = json!(true);
            let mut identity = NativeDomIdentity::default();
            identity.invalidate(1, 7);
            identity
                .bind(&NativeDomObservation {
                    snapshot: verify_production_dom(&snapshot.to_string()).unwrap(),
                    root_object_id: r#"{"injectedScriptId":1,"id":11}"#.into(),
                })
                .unwrap();
            let request = json!({
                "version":2, "kind":"act-element", "session":NONCE,
                "checkSequence":1,"observationId":1,"pageGeneration":7,
                "sourceId":production_dom_source_id("https://example.test/").unwrap(),
                "index":4,"ordinal":2,"action":"click","approvalId":"a".repeat(48),
                "approvedDestination":"https://example.test/clicked",
            });
            let validate = |r: &serde_json::Value, last: u64, held: &NativeDomIdentity| {
                validate_dom_action_request(
                    r.to_string().as_bytes(),
                    NONCE,
                    last,
                    1,
                    7,
                    "https://example.test/",
                    held,
                )
            };
            let (parsed, node) = validate(&request, 0, &identity).unwrap();
            assert_eq!(parsed.action, "click");
            assert!(identity.may_click(&node.unwrap()));
            assert!(
                validate(&request, 1, &identity).is_err(),
                "replayed action frame"
            );
            for (field, value) in [
                ("session", json!("fake")),
                ("action", json!("execute-script")),
                ("approvalId", json!("bad")),
                ("approvalId", json!("A".repeat(48))),
                ("checkSequence", json!(2)),
                ("approvedDestination", json!("https://other.test/clicked")),
                ("approvedDestination", json!("https://example.test/clicked?private=1")),
            ] {
                let mut forged = request.clone();
                forged[field] = value;
                assert!(validate(&forged, 0, &identity).is_err(), "forged {field}");
            }
            let mut forged = request.clone();
            forged["selector"] = json!("button");
            assert!(validate(&forged, 0, &identity).is_err());
            let mut missing_destination = request.clone();
            missing_destination.as_object_mut().unwrap().remove("approvedDestination");
            assert!(validate(&missing_destination, 0, &identity).is_err());
            let mut stale = request.clone();
            stale["ordinal"] = json!(1);
            assert!(validate(&stale, 0, &identity).unwrap().1.is_none());
            identity.invalidate(2, 7);
            assert!(validate(&request, 0, &identity).unwrap().1.is_none());
            let (disabled, _) = native_dom_recheck_case();
            assert!(!disabled.may_click(&disabled.reference(4).unwrap()));
        }

        #[test]
        fn production_exact_click_is_atomic_dom_activation_not_verified_pointer_or_effect() {
            assert!(DOM_EXACT_CLICK_JS.starts_with("function(slot, approvedDestination)"));
            let mutation = DOM_EXACT_CLICK_JS
                .rfind("this.state.changed = true;")
                .unwrap();
            let click = DOM_EXACT_CLICK_JS.find("node.click();").unwrap();
            assert!(mutation > DOM_EXACT_CLICK_JS.find("this.nodes[slot]").unwrap());
            assert!(mutation < click);
            for forbidden in [
                "querySelector",
                "innerHTML",
                "outerHTML",
                "eval(",
                "Function(",
                "fetch(",
                "document.cookie",
                "localStorage",
                "dispatchMouseEvent",
            ] {
                assert!(!DOM_EXACT_CLICK_JS.contains(forbidden));
            }
            let url = "https://example.test/";
            let positive = serde_json::json!({"result":{"type":"object","value":{
                "dispatched":true,"targetHref":"https://example.test/clicked"
            }}});
            assert_eq!(
                parse_dom_activation_response(&positive.to_string(), url),
                Ok((
                    true,
                    Some(format!(
                        "{:x}",
                        Sha256::digest(b"https://example.test/clicked")
                    )),
                    None
                )),
            );
            let stale = serde_json::json!({"result":{"type":"object","value":{
                "dispatched":false,"targetHref":null,"staleReason":"mutation-observed"
            }}});
            assert_eq!(
                parse_dom_activation_response(&stale.to_string(), url),
                Ok((false, None, Some("mutation-observed")))
            );
            for raw in ["SECRET_PAGE_TEXT", "<script>", "selector", ""] {
                let mut invalid = stale.clone();
                invalid["result"]["value"]["staleReason"] = json!(raw);
                assert!(parse_dom_activation_response(&invalid.to_string(), url).is_err());
            }
            let mut missing = stale.clone();
            missing["result"]["value"].as_object_mut().unwrap().remove("staleReason");
            assert!(parse_dom_activation_response(&missing.to_string(), url).is_err());
            assert_eq!(closed_dom_stale_reason("node-detached"), Some("node-detached"));
            for bad in [
                "https://example.test/",
                "https://other.example/clicked",
                "javascript:alert(1)",
                "https://example.test/clicked?secret=1",
                "https://example.test/clicked?",
                "https://example.test/clicked#",
                "https://example.test/clicked#fragment",
                "https://example.test:444/clicked",
                "https://user@example.test/clicked",
                "http://example.test/clicked",
            ] {
                let mut forged = positive.clone();
                forged["result"]["value"]["targetHref"] = json!(bad);
                assert!(parse_dom_activation_response(&forged.to_string(), url).is_err());
            }
            assert!(parse_dom_activation_response(r#"{"exceptionDetails":{"text":"private"},"result":{"type":"boolean","value":true}}"#, url).is_err());
            assert!(parse_dom_activation_response(
                r#"{"result":{"type":"object","value":true}}"#,
                url
            )
            .is_err());
        }

        #[test]
        fn production_link_click_checks_original_href_and_side_effect_flags_before_click() {
            let script = DOM_EXACT_CLICK_JS;
            let click = script.find("node.click();").unwrap();
            let stale = script.rfind("this.state.changed = true;").unwrap();
            let retained = script.find("const node = this.nodes[slot]").unwrap();
            assert!(retained < stale && stale < click);
            for preflight in [
                "this.check(slot)",
                "node.isConnected",
                "node.ownerDocument !== document",
                "node.tagName !== 'A'",
                "node.hasAttribute('download')",
                "node.hasAttribute('ping')",
                "node.target.toLowerCase() !== '_self'",
                "document.head && document.head.firstElementChild",
                "headNode.hasAttribute('target')",
                "headVisits++ < 128",
                "targetHref.includes('?')",
                "targetHref.includes('#')",
                "new URL(targetHref)",
                "new URL(document.location.href)",
                "source.protocol !== 'https:'",
                "destination.protocol !== 'https:'",
                "destination.origin !== source.origin",
                "destination.port !== ''",
                "source.port !== ''",
                "destination.username !== ''",
                "destination.password !== ''",
                "destination.href === source.href",
            ] {
                let at = script
                    .find(preflight)
                    .unwrap_or_else(|| panic!("missing {preflight}"));
                assert!(at < stale, "{preflight} must precede the mutation latch");
                assert!(at < click, "{preflight} must precede DOM click");
            }
            assert!(script.contains("const denied = (reason) => ({dispatched:false,targetHref:null,staleReason:reason})"));
            assert!(script.contains("return denied('destination-changed')"));
            assert!(script.contains("return {dispatched:true,targetHref};"));
            assert!(!script.contains("querySelector"));
            assert!(!script.contains("getElementById"));
            assert!(!script.contains("eval("));
            assert!(!script.contains("document.createElement"));
            assert!(!script.contains("dispatchMouseEvent"));
        }

        #[test]
        fn production_popup_gesture_requires_exact_retained_blank_anchor_and_closed_destination() {
            let script = DOM_EXACT_POPUP_CLICK_JS;
            let dispatch = script.find("node.click();").unwrap();
            let burn = script
                .find("this.state.changed = true;\n      node.click();")
                .unwrap();
            for required in [
                "this.observer.takeRecords().length",
                "node.isConnected",
                "node.ownerDocument !== document",
                "node.tagName !== 'A'",
                "node.getAttribute('target').toLowerCase() !== '_blank'",
                "!node.hasAttribute('target')",
                "node.hasAttribute('download')",
                "node.hasAttribute('ping')",
                "destination.protocol !== 'https:'",
                "destination.pathname !== '/'",
                "destination.search !== ''",
                "destination.hash !== ''",
                "destination.href !== targetHref",
            ] {
                assert!(
                    script.find(required).is_some_and(|index| index < burn),
                    "pre-dispatch check missing: {required}"
                );
            }
            assert!(burn < dispatch);
            assert!(!script.contains("querySelector"));
            assert!(!script.contains("window.open"));
            assert!(!script.contains("document.createElement"));
            let original = "https://source.example/";
            let target = "https://popup.example/";
            let raw = serde_json::json!({"result":{"type":"object","value":{
                "dispatched":true,"targetHref":target
            }}})
            .to_string();
            assert_eq!(
                parse_dom_popup_activation_response(&raw, original),
                Ok((
                    true,
                    Some(format!("{:x}", Sha256::digest(target.as_bytes()))),
                    None
                ))
            );
            assert!(
                parse_dom_activation_response(&raw, original).is_err(),
                "ordinary click must not inherit popup destination authority"
            );
            for denied in [
                "http://popup.example/",
                "https://popup.example/path",
                "https://popup.example/?token=1",
                "https://user@popup.example/",
                "javascript:alert(1)",
            ] {
                let bad = serde_json::json!({"result":{"type":"object","value":{
                    "dispatched":true,"targetHref":denied
                }}})
                .to_string();
                assert!(parse_dom_popup_activation_response(&bad, original).is_err());
            }
        }

        #[test]
        fn production_page_popup_intent_is_original_one_use_bounded_and_fail_closed() {
            let original = "https://example.test/";
            let target = "https://popup.example.test/";
            let slot = Mutex::new(PopupExpectation::default());
            assert!(
                !register_blocked_popup(&slot, "session", original, original, target, 1),
                "unsolicited native event cannot grant continuation"
            );
            slot.lock().unwrap().arm("approval-1", 1);
            assert!(!register_blocked_popup(
                &slot,
                "session",
                "https://other.test/",
                original,
                target,
                1
            ));
            assert!(!register_blocked_popup(
                &slot, "session", original, original, target, 2
            ));
            for denied in [
                "http://popup.example.test/",
                "https://popup.example.test/a",
                "https://popup.example.test/?x=1",
                "javascript:alert(1)",
            ] {
                assert!(!register_blocked_popup(
                    &slot, "session", original, original, denied, 1
                ));
            }
            assert!(slot.lock().unwrap().candidate.is_none());
            assert!(register_blocked_popup(
                &slot, "session", original, original, target, 1
            ));
            assert!(!register_blocked_popup(
                &slot, "session", original, original, target, 1
            ));
            slot.lock().unwrap().finish(
                "approval-1",
                Some(format!("{:x}", Sha256::digest(target.as_bytes()))),
            );
            let consumed = slot.lock().unwrap().consume().unwrap();
            assert_eq!(consumed.destination, target);
            assert_eq!(consumed.source_url, original);
            assert_eq!(consumed.page_generation, 1);
            assert_eq!(consumed.id.len(), 64);
            assert!(slot.lock().unwrap().consume().is_none());
        }

        #[test]
        fn production_popup_remaining_lifetime_is_original_and_never_rounded_up() {
            let started = Instant::now();
            assert_eq!(popup_remaining_lifetime_ms(started, started), Some(30_000));
            assert_eq!(
                popup_remaining_lifetime_ms(started, started + Duration::from_secs(12)),
                Some(18_000)
            );
            assert_eq!(
                popup_remaining_lifetime_ms(started, started + Duration::from_millis(29_999)),
                Some(1)
            );
            assert_eq!(
                popup_remaining_lifetime_ms(started, started + Duration::from_micros(29_999_001)),
                None
            );
            assert_eq!(
                popup_remaining_lifetime_ms(started, started + PRODUCTION_POPUP_LIFETIME),
                None
            );
            assert_eq!(
                popup_remaining_lifetime_ms(started, started + Duration::from_secs(31)),
                None
            );
            assert_eq!(
                popup_remaining_lifetime_ms(started + Duration::from_secs(1), started),
                None
            );
            for remaining in [Some(18_000), None] {
                let reply = ChildPopupCaptureReply {
                    version: 2,
                    kind: "popup-capture",
                    session: "session",
                    check_sequence: 1,
                    page_generation: 1,
                    state: if remaining.is_some() {
                        "CAPTURED"
                    } else {
                        "DENIED"
                    },
                    intent_id: remaining.map(|_| "a".repeat(64)),
                    destination: remaining.map(|_| "https://example.test/".to_owned()),
                    source_sha256: remaining.map(|_| "b".repeat(64)),
                    remaining_lifetime_ms: remaining,
                };
                let value = serde_json::to_value(reply).unwrap();
                assert_eq!(
                    value.get("remainingLifetimeMs").and_then(|v| v.as_u64()),
                    remaining
                );
                assert_eq!(
                    value.get("remainingLifetimeMs").is_some(),
                    remaining.is_some()
                );
            }
        }

        #[test]
        fn production_popup_expectation_requires_matching_dispatch_in_either_order() {
            let original = "https://example.test/";
            let target = "https://popup.example.test/";
            let digest = format!("{:x}", Sha256::digest(target.as_bytes()));
            let slot = Mutex::new(PopupExpectation::default());
            for event_first in [true, false] {
                slot.lock().unwrap().arm("approval", 1);
                if !event_first {
                    slot.lock()
                        .unwrap()
                        .finish("approval", Some(digest.clone()));
                }
                assert!(register_blocked_popup(
                    &slot, "session", original, original, target, 1
                ));
                if event_first {
                    slot.lock()
                        .unwrap()
                        .finish("approval", Some(digest.clone()));
                }
                assert_eq!(slot.lock().unwrap().consume().unwrap().destination, target);
                assert!(!register_blocked_popup(
                    &slot, "session", original, original, target, 1
                ));
            }
            for failure in [None, Some("wrong-digest".to_owned())] {
                slot.lock().unwrap().arm("approval", 1);
                assert!(register_blocked_popup(
                    &slot, "session", original, original, target, 1
                ));
                slot.lock().unwrap().finish("approval", failure);
                assert!(slot.lock().unwrap().consume().is_none());
                assert!(!register_blocked_popup(
                    &slot, "session", original, original, target, 1
                ));
            }
            slot.lock().unwrap().arm("approval", 1);
            assert!(register_blocked_popup(
                &slot, "session", original, original, target, 1
            ));
            assert!(
                slot.lock().unwrap().consume().is_none(),
                "unconfirmed event is burned"
            );
            slot.lock()
                .unwrap()
                .finish("approval", Some(digest.clone()));
            assert!(slot.lock().unwrap().consume().is_none());
            slot.lock().unwrap().arm("approval", 1);
            slot.lock()
                .unwrap()
                .finish("approval", Some(digest.clone()));
            slot.lock().unwrap().arm.as_mut().unwrap().started =
                Instant::now() - PRODUCTION_POPUP_LIFETIME - Duration::from_secs(1);
            assert!(!register_blocked_popup(
                &slot, "session", original, original, target, 1
            ));
            assert!(slot.lock().unwrap().consume().is_none());
            slot.lock().unwrap().arm("approval", 1);
            assert!(register_blocked_popup(
                &slot, "session", original, original, target, 1
            ));
            slot.lock().unwrap().finish("approval", Some(digest));
            slot.lock().unwrap().arm.as_mut().unwrap().started =
                Instant::now() - PRODUCTION_POPUP_LIFETIME - Duration::from_secs(1);
            assert!(slot.lock().unwrap().consume().is_none());
        }

        #[test]
        fn production_popup_download_permission_vetoes_die_on_missing_args_or_hresult() {
            let source = include_str!("clack-browser-host.rs");
            let handlers = [
                (
                    "let new_window = NewWindowRequestedEventHandler::create",
                    "let mut popup_token",
                    "SetHandled(true)",
                    "production.popup.args-missing",
                    "production.popup.veto-failed",
                ),
                (
                    "let download = DownloadStartingEventHandler::create",
                    "let mut download_token",
                    "SetCancel(true)",
                    "production.download.args-missing",
                    "production.download.veto-failed",
                ),
                (
                    "let permission = PermissionRequestedEventHandler::create",
                    "let mut permission_token",
                    "SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)",
                    "production.permission.args-missing",
                    "production.permission.veto-failed",
                ),
            ];
            for (begin, end, veto, missing, failed) in handlers {
                let segment = source
                    .split_once(begin)
                    .unwrap()
                    .1
                    .split_once(end)
                    .unwrap()
                    .0;
                assert!(segment.contains("let Some(args) = args else"));
                assert!(segment.contains(veto), "missing COM veto: {veto}");
                assert!(
                    segment.contains(missing),
                    "missing args must be fatal: {missing}"
                );
                assert!(segment.contains(failed), "HRESULT must be fatal: {failed}");
                assert!(segment.contains(".is_err()"), "must check COM HRESULT");
                assert_eq!(segment.matches("production_fatal_feature_veto(").count(), 2);
            }
            let fatal = source
                .split_once("fn production_fatal_feature_veto(")
                .unwrap()
                .1
                .split_once("fn broker_finish_on_ui(")
                .unwrap()
                .0;
            assert!(fatal.contains("stats.broken.store(true, Ordering::Release)"));
            assert!(fatal.contains("std::process::exit(1)"));
        }

        #[test]
        fn production_document_navigation_is_exact_and_one_use() {
            let original = "https://example.test/start";
            assert!(production_document_navigation_allowed(original, original));
            for blocked in [
                "https://example.test/new-page",
                "https://example.test:443/start",
                "https://example.test/styles/site.css",
                "https://other.example/start",
                "https://example.test:444/start",
                "http://example.test/start",
                "javascript:alert(1)",
                "https://user@example.test/start",
                "https://example.test/start?",
                "https://example.test/start#",
                "https://example.test/start?token=secret",
                "https://example.test/start#secret",
                "https://example.test\\bad",
                "about:blank",
            ] {
                assert!(
                    !production_document_navigation_allowed(blocked, original),
                    "unexpected document navigation allowed: {blocked}"
                );
            }
            let admission = ProductionNetworkAdmission::default();
            assert!(!admission.navigation(original, original));
            admission.armed.store(true, Ordering::Release);
            assert!(!admission.navigation("https://example.test/next", original));
            assert!(admission.navigation(original, original));
            assert!(!admission.navigation(original, original));
            assert!(!admission.navigation("https://example.test/next", original));
            let host_source = include_str!("clack-browser-host.rs");
            assert!(host_source.contains("production_document_navigation_allowed("));
            assert!(host_source.contains("&current_url, &nav_expected_url"));
            assert!(host_source.contains("production.navigation.veto-failed"));
            assert!(host_source.contains("production.resource.args-missing"));
        }

        #[test]
        fn production_network_admission_separates_document_and_passive_com_contexts() {
            let original = "https://example.test/start";
            let admission = ProductionNetworkAdmission::default();
            let doc = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT;
            let css = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET;
            let image = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE;
            let font = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT;
            let resource = |method, uri, context| {
                admission.resource(
                    method,
                    uri,
                    original,
                    context,
                    COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT,
                )
            };
            assert_eq!(resource("GET", original, doc), None);
            admission.armed.store(true, Ordering::Release);
            assert_eq!(resource("GET", "https://example.test/site.css", css), None);
            assert_eq!(resource("GET", "https://example.test/next", doc), None);
            // ResourceRequested may precede NavigationStarting.
            assert_eq!(
                resource("GET", original, doc),
                Some(ProductionResource::Document)
            );
            assert!(admission.navigation(original, original));
            assert_eq!(resource("GET", original, doc), None);
            assert!(!admission.navigation(original, original));
            for (uri, context, expected) in [
                ("https://example.test/site.css", css, "text/css"),
                ("https://example.test/pixel.png", image, "image/png"),
                ("https://example.test/font.woff2", font, "font/woff2"),
            ] {
                let Some(ProductionResource::Passive(mimes)) = resource("GET", uri, context) else {
                    panic!("passive fixture resource denied: {uri}");
                };
                assert!(mimes.contains(&expected));
                assert!(!mimes.contains(&"text/html"));
                assert!(!mimes.contains(&"application/javascript"));
            }
            for context in [
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT(999),
                doc,
            ] {
                assert_eq!(
                    resource("GET", "https://example.test/pixel.png", context),
                    None
                );
            }
            for uri in [
                "https://other.example/pixel.png",
                "https://example.test:444/pixel.png",
                "https://example.test/pixel.png?write=1",
                "https://example.test/pixel.png?",
                "https://example.test/pixel.png#fragment",
                "https://example.test/pixel.png/next",
                "https://example.test/pixel.svg",
                "https://example.test/write",
                "https://example.test/script.js",
            ] {
                assert_eq!(resource("GET", uri, image), None, "unexpected URI {uri}");
            }
            assert_eq!(
                resource("POST", "https://example.test/pixel.png", image),
                None
            );
            assert_eq!(resource("GET", "https://example.test/pixel.png", css), None);
            assert_eq!(
                resource("GET", "https://example.test/font.woff2", image),
                None
            );
        }

        #[test]
        fn production_network_admission_denies_non_document_request_sources_before_claim() {
            let original = "https://example.test/start";
            let admission = ProductionNetworkAdmission::default();
            admission.armed.store(true, Ordering::Release);
            let doc = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT;
            let image = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE;
            let document_source = COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT;
            let denied_sources = [
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_NONE,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SHARED_WORKER,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SERVICE_WORKER,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS(3),
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS(5),
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS(8),
            ];
            for source in denied_sources {
                assert_eq!(
                    admission.resource("GET", original, original, doc, source),
                    None
                );
            }
            assert!(!admission.document_claimed.load(Ordering::Acquire));
            assert_eq!(
                admission.resource("GET", original, original, doc, document_source),
                Some(ProductionResource::Document)
            );
            for source in denied_sources {
                assert_eq!(
                    admission.resource(
                        "GET",
                        "https://example.test/pixel.png",
                        original,
                        image,
                        source
                    ),
                    None
                );
            }
            assert!(matches!(
                admission.resource(
                    "GET",
                    "https://example.test/pixel.png",
                    original,
                    image,
                    document_source
                ),
                Some(ProductionResource::Passive(_))
            ));
            assert_eq!(
                admission.resource("GET", original, original, doc, document_source),
                None
            );
        }

        #[test]
        fn production_original_link_capture_is_read_only_and_denies_forged_destinations() {
            assert!(DOM_EXACT_LINK_CAPTURE_JS.contains("this.nodes[slot]"));
            assert!(DOM_EXACT_LINK_CAPTURE_JS.contains("this.check(slot)"));
            assert!(DOM_EXACT_LINK_CAPTURE_JS.contains("node.hasAttribute('ping')"));
            assert!(DOM_EXACT_LINK_CAPTURE_JS.contains("node.hasAttribute('download')"));
            assert!(DOM_EXACT_LINK_CAPTURE_JS.contains("headVisits++ < 128"));
            assert!(!DOM_EXACT_LINK_CAPTURE_JS.contains("node.click()"));
            for dangerous in ["querySelector", "fetch(", "XMLHttpRequest", "innerHTML", "eval("] {
                assert!(!DOM_EXACT_LINK_CAPTURE_JS.contains(dangerous));
            }
            let captured = r#"{"result":{"type":"object","value":{"destination":"https://example.test/clicked"}}}"#;
            assert_eq!(
                parse_dom_link_capture_response(captured),
                Ok(Some("https://example.test/clicked".to_owned())),
            );
            assert_eq!(parse_dom_link_capture_response(r#"{"result":{"type":"object","value":null}}"#), Ok(None));
            for forged in [
                r#"{"result":{"type":"object","value":{"destination":"https://evil.test/","extra":1}}}"#,
                r#"{"result":{"type":"object","value":{"destination":"http://example.test/"}}}"#,
                r#"{"result":{"type":"object","value":{"destination":"https://example.test/clicked?secret=1"}}}"#,
                r#"{"result":{"type":"object","value":{"destination":"https://example.test/clicked#f"}}}"#,
                r#"{"result":{"type":"object","value":{"destination":"https://example.test/clicked"},"objectId":"spoof"}}"#,
                r#"{"result":{"type":"object","value":{"destination":"https://example.test/clicked"}},"exceptionDetails":{}}"#,
            ] {
                assert!(parse_dom_link_capture_response(forged).is_err(), "forged capture: {forged}");
            }
        }

        #[test]
        fn production_successor_exact_url_is_independently_one_use_in_both_native_event_orders() {
            let original = "https://example.test/";
            let successor = "https://example.test/clicked";
            let approved_action = "a".repeat(48);
            let doc = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT;
            let source = COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT;
            for resource_first in [false, true] {
                let admission = ProductionNetworkAdmission::default();
                admission.armed.store(true, Ordering::Release);
                assert!(admission.arm_one_use_successor(successor, original, 1, &approved_action).is_err());
                assert!(admission.navigation(original, original));
                assert_eq!(admission.resource("GET", original, original, doc, source), Some(ProductionResource::Document));
                assert!(!admission.navigation(successor, original));
                assert_eq!(admission.resource("GET", successor, original, doc, source), None);
                for denied in [
                    "http://example.test/clicked", "https://other.test/clicked",
                    "https://example.test/clicked?secret=1",
                    "https://example.test/clicked#other",
                    "https://example.test:444/clicked",
                ] {
                    assert!(admission.arm_one_use_successor(denied, original, 1, &approved_action).is_err());
                }
                assert!(admission.arm_one_use_successor(successor, original, 2, &approved_action).is_err());
                assert!(admission.arm_one_use_successor(successor, original, 1, "forged").is_err());
                admission.arm_one_use_successor(successor, original, 1, &approved_action).unwrap();
                assert!(admission.arm_one_use_successor(successor, original, 1, &approved_action).is_err());
                assert!(!admission.navigation("https://example.test/unapproved", original));
                assert_eq!(admission.resource("POST", successor, original, doc, source), None);
                assert_eq!(admission.resource("GET", successor, original, doc,
                    COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SERVICE_WORKER), None);
                assert!(admission.attested_successor_action(successor, 2, Duration::ZERO).is_none());
                if resource_first {
                    assert_eq!(admission.resource("GET", successor, original, doc, source), Some(ProductionResource::Document));
                    assert!(admission.attested_successor_action(successor, 2, Duration::from_millis(1)).is_none(),
                        "a resource callback alone is not a native navigation witness");
                    assert!(admission.navigation(successor, original));
                } else {
                    assert!(admission.navigation(successor, original));
                    assert!(admission.attested_successor_action(successor, 2, Duration::ZERO).is_none(),
                        "a navigation callback alone is not a delivered document");
                    assert_eq!(admission.resource("GET", successor, original, doc, source), Some(ProductionResource::Document));
                }
                assert_eq!(admission.attested_successor_action(successor, 2, Duration::ZERO),
                    Some(approved_action.clone()));
                assert!(admission.attested_successor_action(original, 2, Duration::ZERO).is_none());
                assert!(admission.attested_successor_action(successor, 1, Duration::ZERO).is_none());
                assert!(admission.attested_successor_action(successor, 3, Duration::ZERO).is_none());
                assert!(!admission.navigation(successor, original));
                assert_eq!(admission.resource("GET", successor, original, doc, source), None);
                assert_eq!(admission.resource("GET", original, original, doc, source), None);
                admission.revoke_unclaimed_successor();
                assert!(!admission.navigation(successor, original));
            }
        }

        #[test]
        fn production_dom_recheck_requires_exact_latest_node_index_and_ordinal() {
            let (mut identity, original) = native_dom_recheck_case();
            let validate = |request: &serde_json::Value, last: u64, held: &NativeDomIdentity| {
                validate_dom_recheck_request(
                    request.to_string().as_bytes(),
                    NONCE,
                    last,
                    1,
                    7,
                    "https://example.test/",
                    held,
                )
            };
            let (request, node) = validate(&original, 0, &identity).unwrap();
            let node = node.expect("original node retained by the exact same COM walk");
            assert_eq!(node.slot, 2);
            assert_eq!(node.index, 4);
            assert_eq!(identity.check_reference(&node, 1, 7).unwrap().1, 2);
            let accepted = serde_json::to_value(dom_recheck_reply(&request, true)).unwrap();
            assert_eq!(accepted["state"], "ACCEPTED");
            assert_eq!(accepted["kind"], "element-recheck");
            assert_eq!(accepted["checkSequence"], 1);
            assert_eq!(accepted.as_object().unwrap().len(), 10);
            let serialized = accepted.to_string();
            for forbidden in [
                "objectId",
                "node",
                "selector",
                "script",
                "value",
                "password",
                "injectedScriptId",
                "role",
                "depth",
                "html",
                "description",
            ] {
                assert!(
                    !serialized.contains(forbidden),
                    "private DOM field: {forbidden}"
                );
            }

            for (key, value) in [
                ("ordinal", json!(1)), // same index with different slot
                ("index", json!(2)),   // same slot with different index
                ("observationId", json!(2)),
                ("pageGeneration", json!(8)),
                ("sourceId", json!("a".repeat(64))),
            ] {
                let mut stale = original.clone();
                stale[key] = value;
                let (parsed, node) = validate(&stale, 0, &identity).unwrap();
                assert!(node.is_none(), "mismatch must not dispatch COM: {key}");
                let reply = serde_json::to_value(dom_recheck_reply(&parsed, false)).unwrap();
                assert_eq!(reply["state"], "STALE");
                assert!(reply.get("reason").is_none());
            }

            // Same-index replacement after re-observation has an entirely new
            // retained root and is never the old observation's live Node.
            identity.invalidate(2, 7);
            identity
                .bind(&NativeDomObservation {
                    snapshot: verify_production_dom(&production_dom_case().to_string()).unwrap(),
                    root_object_id: r#"{"injectedScriptId":1,"id":12}"#.into(),
                })
                .unwrap();
            assert!(identity.check_reference(&node, 1, 7).is_err());
            assert!(validate(&original, 0, &identity).unwrap().1.is_none());
        }

        #[test]
        fn production_dom_recheck_denies_replay_skips_forged_fields_and_unbounded_frames() {
            let (identity, request) = native_dom_recheck_case();
            let validate = |candidate: &serde_json::Value, last: u64| {
                validate_dom_recheck_request(
                    candidate.to_string().as_bytes(),
                    NONCE,
                    last,
                    1,
                    7,
                    "https://example.test/",
                    &identity,
                )
            };
            assert!(validate(&request, 0).unwrap().1.is_some());
            assert!(validate(&request, 1).is_err()); // repeated sequence
            let mut next = request.clone();
            next["checkSequence"] = json!(2);
            assert!(validate(&next, 1).unwrap().1.is_some());
            assert!(validate(&next, 0).is_err()); // skipped sequence
            next["checkSequence"] = json!(PRODUCTION_DOM_MAX_CHECKS);
            assert!(validate(&next, PRODUCTION_DOM_MAX_CHECKS - 1).is_ok());
            next["checkSequence"] = json!(PRODUCTION_DOM_MAX_CHECKS + 1);
            assert!(validate(&next, PRODUCTION_DOM_MAX_CHECKS).is_err());

            for (key, value) in [
                ("session", json!("not-the-session")),
                ("version", json!(1)),
                ("kind", json!("execute-javascript")),
                ("checkSequence", json!(0)),
                ("observationId", json!(0)),
                ("pageGeneration", json!(0)),
                ("ordinal", json!(PRODUCTION_DOM_MAX_ELEMENTS)),
                ("index", json!(0)),
                ("index", json!(PRODUCTION_DOM_MAX_VISITS + 1)),
                ("sourceId", json!("ABCDEF".repeat(11))),
            ] {
                let mut forged = request.clone();
                forged[key] = value;
                assert!(
                    validate(&forged, 0).is_err(),
                    "forged field accepted: {key}"
                );
            }
            for field in [
                "selector",
                "javascript",
                "objectId",
                "value",
                "action",
                "node",
            ] {
                let mut forged = request.clone();
                forged[field] = json!("private page data");
                assert!(
                    validate(&forged, 0).is_err(),
                    "extra field accepted: {field}"
                );
            }
            let mut missing = request.clone();
            missing.as_object_mut().unwrap().remove("ordinal");
            assert!(validate(&missing, 0).is_err());
            assert!(validate_dom_recheck_request(
                &vec![b'x'; 1025],
                NONCE,
                0,
                1,
                7,
                "https://example.test/",
                &identity
            )
            .is_err());
            assert!(validate_dom_recheck_request(
                b"{",
                NONCE,
                0,
                1,
                7,
                "https://example.test/",
                &identity
            )
            .is_err());
        }

        #[cfg(debug_assertions)]
        #[test]
        fn debug_owned_heading_replacement_is_fixed_origin_bound_and_never_exposes_page_script() {
            let (identity, mut request) = native_dom_recheck_case();
            request["sourceId"] = json!(production_dom_source_id("https://127.0.0.1/").unwrap());
            request["debugReplaceHeading"] = json!(true);
            let parsed = validate_dom_recheck_request(
                request.to_string().as_bytes(),
                NONCE,
                0,
                1,
                7,
                "https://127.0.0.1/",
                &identity,
            )
            .unwrap();
            assert_eq!(parsed.0.debug_replace_heading, Some(true));
            assert!(parsed.1.is_some());
            assert!(
                validate_dom_recheck_request(
                    request.to_string().as_bytes(),
                    NONCE,
                    0,
                    1,
                    7,
                    "https://example.test/",
                    &identity,
                )
                .is_err(),
                "debug replacement cannot target public hosts"
            );
            request["debugReplaceHeading"] = json!(false);
            assert!(validate_dom_recheck_request(
                request.to_string().as_bytes(),
                NONCE,
                0,
                1,
                7,
                "https://127.0.0.1/",
                &identity,
            )
            .is_err());

            assert!(DOM_DEBUG_REPLACE_HEADING_JS.contains("node.tagName !== 'H1'"));
            assert!(DOM_DEBUG_REPLACE_HEADING_JS.contains("document.createElement('h1')"));
            assert!(DOM_DEBUG_REPLACE_HEADING_JS
                .contains("node.parentNode.replaceChild(successor, node)"));
            assert!(DOM_DEBUG_REPLACE_HEADING_JS.contains("this.state.changed = true"));
            for forbidden in [
                "querySelector(",
                "getAttribute(",
                ".value",
                ".textContent",
                "fetch(",
                "WebSocket(",
                "XMLHttpRequest(",
                "localStorage",
                ".outerHTML",
            ] {
                assert!(!DOM_DEBUG_REPLACE_HEADING_JS.contains(forbidden));
            }
            assert!(parse_dom_debug_replacement_response(
                r#"{"result":{"type":"boolean","value":true}}"#
            ));
            assert!(!parse_dom_debug_replacement_response(
                r#"{"result":{"type":"boolean","value":false}}"#
            ));
            assert!(!parse_dom_debug_replacement_response(
                r#"{"result":{"type":"object","subtype":"node"}}"#
            ));
        }

        #[cfg(debug_assertions)]
        #[test]
        fn debug_owned_exact_link_mutations_are_closed_source_only_and_fail_shut() {
            let (identity, request) = native_dom_recheck_case();
            let mut owned = request.clone();
            owned["sourceId"] = json!(production_dom_source_id("https://127.0.0.1/").unwrap());
            for kind in ["unrelated", "replace-link", "href-change", "head-change",
                "head-attr-value", "hide-ancestor", "form-mutation", "form-attr-value",
                "link-text"] {
                let mut named = owned.clone();
                named["debugMutationKind"] = json!(kind);
                let (parsed, retained) = validate_dom_recheck_request(
                    named.to_string().as_bytes(), NONCE, 0, 1, 7,
                    "https://127.0.0.1/", &identity,
                ).expect("closed debug mutation in owned source");
                assert_eq!(parsed.debug_mutation_kind.as_deref(), Some(kind));
                assert!(retained.is_some());
                assert!(validate_dom_recheck_request(
                    named.to_string().as_bytes(), NONCE, 0, 1, 7,
                    "https://example.test/", &identity,
                ).is_err());
                let mut combined = named.clone();
                combined["debugReplaceHeading"] = json!(true);
                assert!(validate_dom_recheck_request(combined.to_string().as_bytes(),
                    NONCE, 0, 1, 7, "https://127.0.0.1/", &identity).is_err());
            }
            for denied in ["read-cookie", "javascript:alert(1)", "script", "", "Replace-Link"] {
                let mut forged = owned.clone();
                forged["debugMutationKind"] = json!(denied);
                assert!(validate_dom_recheck_request(forged.to_string().as_bytes(),
                    NONCE, 0, 1, 7, "https://127.0.0.1/", &identity).is_err());
            }
            assert!(DOM_DEBUG_MUTATE_LINK_JS.contains("if (this.check(slot)) return false"));
            assert!(DOM_DEBUG_MUTATE_LINK_JS.contains("const node = this.nodes[slot]"));
            assert!(DOM_DEBUG_MUTATE_LINK_JS.contains("node.parentNode.replaceChild(node.cloneNode(true), node)"));
            assert!(DOM_DEBUG_MUTATE_LINK_JS.contains("document.body.appendChild(sibling)"));
            assert!(DOM_DEBUG_MUTATE_LINK_JS.contains("document.location.href !== 'https://127.0.0.1/'"));
            assert!(include_str!("clack-browser-host.rs").contains("settings.SetIsScriptEnabled(false)?"));
            for forbidden in ["querySelector", "getElementById", "fetch(", "eval(",
                "Function(", "document.cookie", "localStorage", "window.open",
                "document.write", "XMLHttpRequest"] {
                assert!(!DOM_DEBUG_MUTATE_LINK_JS.contains(forbidden));
            }
        }

        #[test]
        fn production_dom_recheck_accepts_only_real_node_remote_object() {
            let actual = json!({"result":{
                "type":"object", "subtype":"node",
                "className":"HTMLButtonElement",
                "objectId":r#"{"injectedScriptId":1,"id":21}"#
            }});
            assert!(parse_dom_node_recheck_response(&actual.to_string()));
            for fake in [
                json!({"result":{"type":"object","objectId":"abc"}}),
                json!({"result":{"type":"object","subtype":"null","value":null}}),
                json!({"result":{"type":"boolean","value":true}}),
                json!({"result":{"type":"object","subtype":"node","value":true}}),
                json!({"result":{"type":"object","subtype":"node","objectId":"abc","value":true}}),
                json!({"result":{"type":"object","subtype":"array","objectId":"abc"}}),
                json!({"result":{"type":"object","subtype":"node","objectId":""}}),
                json!({"result":{"type":"object","subtype":"node","objectId":"X".repeat(257)}}),
                json!({"result":{"type":"object","subtype":"node","objectId":"abc"},
                    "exceptionDetails":{"text":"private renderer error"}}),
            ] {
                assert!(!parse_dom_node_recheck_response(&fake.to_string()));
            }
            assert!(!parse_dom_node_recheck_response("{invalid"));
            assert!(!parse_dom_node_recheck_response(&"x".repeat(2049)));
        }

        #[test]
        fn production_dom_recheck_uses_fixed_read_only_mutation_latched_com_probe() {
            assert!(DOM_NODE_RECHECK_JS.starts_with("function(slot)"));
            assert!(DOM_NODE_RECHECK_JS.contains("if (this.check(slot)) return null"));
            assert!(DOM_NODE_RECHECK_JS.contains("this.nodes[slot]"));
            assert!(DOM_NODE_RECHECK_JS.contains("node.isConnected"));
            assert!(DOM_NODE_RECHECK_JS.contains("node.ownerDocument === document"));
            for forbidden in [
                "querySelector",
                "getAttribute",
                "textContent",
                "innerHTML",
                "outerHTML",
                "fetch(",
                "location.href",
                "document.cookie",
                "localStorage",
                "eval(",
                "Function(",
                ".click(",
                ".focus(",
                ".value",
            ] {
                assert!(!DOM_NODE_RECHECK_JS.contains(forbidden));
            }
        }

        #[test]
        fn production_native_dom_identity_retains_exact_node_and_revokes_stale_observations() {
            let snapshot = verify_production_dom(&production_dom_case().to_string()).unwrap();
            let mut identity = NativeDomIdentity::default();
            identity.invalidate(1, 7);
            identity
                .bind(&NativeDomObservation {
                    snapshot: snapshot.clone(),
                    root_object_id: r#"{"injectedScriptId":1,"id":10}"#.into(),
                })
                .unwrap();
            let old_button = identity.reference(4).unwrap();
            assert_eq!(identity.check_reference(&old_button, 1, 7).unwrap().1, 2);
            assert!(identity.reference(3).is_err()); // never select by a fallback index
            assert_eq!(
                identity.check_reference(&old_button, 1, 8).unwrap_err(),
                "observation-element-stale"
            );

            // Replacement with the identical role and tree position has a
            // different retained COM object. Re-observation cannot transplant
            // the old reference onto the new element.
            identity.invalidate(2, 7);
            identity
                .bind(&NativeDomObservation {
                    snapshot,
                    root_object_id: r#"{"injectedScriptId":1,"id":11}"#.into(),
                })
                .unwrap();
            let replacement_button = identity.reference(4).unwrap();
            assert_eq!(
                identity.check_reference(&old_button, 2, 7).unwrap_err(),
                "observation-element-stale"
            );
            assert_eq!(
                identity
                    .check_reference(&replacement_button, 2, 7)
                    .unwrap()
                    .1,
                2
            );

            identity.invalidate(3, 8); // native NavigationStarting epoch
            assert_eq!(
                identity
                    .check_reference(&replacement_button, 3, 8)
                    .unwrap_err(),
                "observation-element-stale"
            );
            assert!(identity.reference(4).is_err());
        }

        #[test]
        fn production_native_dom_identity_parser_is_closed_bounded_and_never_exports_handles() {
            let root =
                r#"{"result":{"type":"object","objectId":"{\"injectedScriptId\":1,\"id\":9}"}}"#;
            let parsed = parse_dom_identity_root(root).unwrap();
            assert_eq!(parsed, r#"{"injectedScriptId":1,"id":9}"#);
            assert_eq!(
                parse_dom_identity_root(r#"{"result":{"type":"string","value":"secret"}}"#)
                    .unwrap_err(),
                "observation-identity-invalid"
            );
            assert_eq!(parse_dom_identity_root(&json!({
                "result":{"type":"object","objectId":"X".repeat(DOM_IDENTITY_OBJECT_ID_LIMIT + 1)}
            }).to_string()).unwrap_err(), "observation-identity-bounds");
            let structure = production_dom_case();
            let response = json!({"result":{"type":"object","value":{
                "snapshot": structure, "nodeCount": 3
            }}});
            let verified = parse_dom_identity_snapshot(&response.to_string()).unwrap();
            assert_eq!(verified.elements.len(), 3);
            assert!(!serde_json::to_string(&dom_reply(
                &ParentDomRequest {
                    version: 2,
                    kind: "observe-dom".into(),
                    session: NONCE.into(),
                    observation_id: 1,
                    page_generation: 7,
                    source_id: production_dom_source_id("https://example.test/").unwrap(),
                    #[cfg(debug_assertions)]
                    debug_baseline_probe: None,
                },
                Some(&verified),
                None
            ))
            .unwrap()
            .contains("injectedScriptId"));
            let mut invalid = response.clone();
            invalid["result"]["value"]["nodeCount"] = json!(4);
            assert_eq!(
                parse_dom_identity_snapshot(&invalid.to_string()).unwrap_err(),
                "observation-identity-invalid"
            );
            invalid = response.clone();
            invalid["result"]["value"]["snapshot"]["elements"][0]["name"] = json!("secret");
            assert_eq!(
                parse_dom_identity_snapshot(&invalid.to_string()).unwrap_err(),
                "observation-result-invalid"
            );
            invalid = response;
            invalid["exceptionDetails"] = json!({"text":"private page exception"});
            assert_eq!(
                parse_dom_identity_snapshot(&invalid.to_string()).unwrap_err(),
                "observation-identity-invalid"
            );
        }

        #[test]
        fn production_native_dom_identity_probe_captures_same_walk_and_guards_mutations() {
            let script = production_dom_identity_js().unwrap();
            assert!(!script.contains("data-clack-baseline-probe"));
            assert_eq!(script.matches("identityNodes.push(node)").count(), 1);
            assert!(
                script.find("identityObserver.observe(document").unwrap()
                    < script
                        .find("const walker = document.createTreeWalker")
                        .unwrap()
            );
            assert!(script.contains("node = walker.nextSibling()"));
            assert!(script.contains("if (node.isContentEditable)"));
            assert!(script.contains("result.elements.push({ index: result.visited"));
            assert!(script.contains("return { result, nodes: identityNodes, observer: identityObserver, state: identityState, check };"));
            assert!(!script.contains("return result;"));
            assert!(DOM_CAPTURE_READ_JS.contains("this.observer.takeRecords().length"));
            assert!(script.contains("classify(identityObserver.takeRecords())"));
            assert!(DOM_CAPTURE_READ_JS.contains("this.state.changed = true"));
            assert!(DOM_NODE_RECHECK_JS.contains("this.check(slot)"));
            assert!(DOM_NODE_RECHECK_JS.contains("this.nodes[slot]"));
            assert!(DOM_NODE_RECHECK_JS.contains("node.isConnected"));
            assert!(DOM_NODE_RECHECK_JS.contains("node.ownerDocument === document"));
            for forbidden in [
                "querySelector(",
                "getAttribute(",
                ".value",
                ".textContent",
                "fetch(",
                "localStorage",
                ".outerHTML",
                ".innerHTML",
            ] {
                assert!(
                    !script.contains(forbidden),
                    "unsafe identity probe: {forbidden}"
                );
                assert!(!DOM_NODE_RECHECK_JS.contains(forbidden));
            }
        }

        #[cfg(debug_assertions)]
        #[test]
        fn debug_baseline_capture_race_hook_is_fixed_owned_and_pre_baseline() {
            let normal = production_dom_identity_js().unwrap();
            let injected = production_dom_identity_js_with_baseline_probe(true).unwrap();
            assert!(!normal.contains("data-clack-baseline-probe"));
            assert_eq!(injected.matches("data-clack-baseline-probe").count(), 2);
            assert!(injected.find("identityObserver.observe(document").unwrap()
                < injected.find("baselineProbeHead.setAttribute").unwrap());
            assert!(injected.find("baselineProbeHead.removeAttribute").unwrap()
                < injected.find("const headBaseline =").unwrap());
            assert!(injected.find("baselineProbeHead.removeAttribute").unwrap()
                < injected.find("const securityBaseline =").unwrap());
            assert!(injected.find("baselineProbeHead.removeAttribute").unwrap()
                < injected.find("identityNodes.push(node)").unwrap());
            assert!(DOM_BASELINE_RACE_READ_JS.contains("secondDenied"));
            assert!(DOM_BASELINE_RACE_READ_JS.contains("this.observer.takeRecords()"));
            for forbidden in ["querySelector(", "fetch(", ".innerHTML", ".outerHTML", "localStorage"] {
                assert!(!injected.contains(forbidden));
                assert!(!DOM_BASELINE_RACE_READ_JS.contains(forbidden));
            }
        }

        fn production_dom_control_case() -> serde_json::Value {
            // The two missing visit indexes stand for sensitive fixture-only
            // INPUTs that are counted but NEVER represented in elements.
            json!({
                "version": 2, "visited": 12, "truncated": true,
                "omittedFields": 2,
                "elements": [
                    {"index":1,"role":"form","depth":0,"headingLevel":null,
                        "visible":true,"enabled":true,"checked":null,"selected":null,
                        "expanded":null,"controlType":null},
                    {"index":2,"role":"input","depth":1,"headingLevel":null,
                        "visible":true,"enabled":true,"checked":null,"selected":null,
                        "expanded":null,"controlType":"text","required":true},
                    {"index":5,"role":"checkbox","depth":1,"headingLevel":null,
                        "visible":true,"enabled":true,"checked":true,"selected":null,
                        "expanded":null,"controlType":"checkbox"},
                    {"index":6,"role":"select","depth":1,"headingLevel":null,
                        "visible":true,"enabled":true,"checked":null,"selected":null,
                        "expanded":null,"controlType":"select"},
                    {"index":7,"role":"option","depth":2,"headingLevel":null,
                        "visible":false,"enabled":true,"checked":null,"selected":true,
                        "expanded":null,"controlType":null},
                    {"index":8,"role":"textbox","depth":1,"headingLevel":null,
                        "visible":true,"enabled":true,"checked":null,"selected":null,
                        "expanded":null,"controlType":"textarea"},
                    {"index":9,"role":"button","depth":1,"headingLevel":null,
                        "visible":true,"enabled":false,"checked":null,"selected":null,
                        "expanded":false,"controlType":"submit"},
                    {"index":11,"role":"label","depth":1,"headingLevel":null,
                        "visible":true,"enabled":true,"checked":null,"selected":null,
                        "expanded":null,"controlType":null},
                    {"index":12,"role":"radio","depth":1,"headingLevel":null,
                        "visible":true,"enabled":true,"checked":false,"selected":null,
                        "expanded":true,"controlType":"radio"}
                ]
            })
        }

        #[test]
        fn production_dom_control_states_are_closed_nullable_and_secrets_absent() {
            let value = production_dom_control_case();
            let verified = verify_production_dom(&value.to_string()).unwrap();
            assert_eq!(verified.visited, 12);
            assert_eq!(verified.omitted_fields, 2);
            assert!(verified.truncated);
            assert_eq!(verified.elements.len(), 9);
            assert_eq!(verified.elements[2].role, "checkbox");
            assert_eq!(verified.elements[2].checked, Some(true));
            assert_eq!(verified.elements[1].required, Some(true));
            assert_eq!(verified.elements[4].role, "option");
            assert_eq!(verified.elements[4].selected, Some(true));
            assert!(!verified.elements[4].visible);
            assert_eq!(verified.elements[6].role, "button");
            assert!(!verified.elements[6].enabled);
            assert_eq!(verified.elements[6].expanded, Some(false));
            assert_eq!(verified.elements[8].checked, Some(false));
            assert_eq!(verified.elements[8].expanded, Some(true));
            let request = ParentDomRequest {
                version: 2,
                kind: "observe-dom".into(),
                session: NONCE.into(),
                observation_id: 1,
                page_generation: 1,
                source_id: production_dom_source_id("https://example.test/").unwrap(),
                #[cfg(debug_assertions)]
                debug_baseline_probe: None,
            };
            let wire = serde_json::to_string(&dom_reply(&request, Some(&verified), None))
                .expect("closed control-state frame");
            assert!(wire.len() < PRODUCTION_DOM_FRAME_LIMIT);
            let serialized: serde_json::Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(serialized["omittedFields"], 2);
            assert_eq!(serialized["elements"][2]["checked"], true);
            assert_eq!(serialized["elements"][1]["required"], true);
            assert_eq!(serialized["elements"][4]["selected"], true);
            assert_eq!(serialized["elements"][6]["enabled"], false);
            assert_eq!(serialized["elements"][6]["expanded"], false);
            assert_eq!(
                serialized["elements"][0]["checked"],
                serde_json::Value::Null
            );
            for secret_field in [
                "accessibleName",
                "ariaLabel",
                "innerHTML",
                "textContent",
                "rawHtml",
                "fieldValue",
                "password",
                "hidden",
                "file",
                "href",
                "labelText",
                "sessionToken",
                "secret",
            ] {
                assert!(
                    !wire.contains(secret_field),
                    "secret field leaked: {secret_field}"
                );
            }
            // No representation exists at either omitted visit index.
            assert!(!verified
                .elements
                .iter()
                .any(|item| item.index == 3 || item.index == 4));
        }

        #[test]
        fn production_dom_rejects_sensitive_types_forged_states_and_extra_page_fields() {
            let base = production_dom_control_case();
            let check = |value: &serde_json::Value| verify_production_dom(&value.to_string());
            for kind in [
                "password",
                "hidden",
                "file",
                "url",
                "datetime-local",
                "custom-unknown",
                "PASSWORD",
                "",
                "Text",
            ] {
                let mut forged = base.clone();
                forged["elements"][1]["controlType"] = json!(kind);
                assert_eq!(
                    check(&forged).unwrap_err(),
                    "observation-control-type-denied"
                );
            }
            let mut forged = base.clone();
            forged["elements"][2]["role"] = json!("input");
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-role-invalid"
            );
            forged = base.clone();
            forged["elements"][2]["controlType"] = json!("text");
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-role-invalid"
            );
            forged = base.clone();
            forged["elements"][2]["checked"] = serde_json::Value::Null;
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-role-invalid"
            );
            forged = base.clone();
            forged["elements"][1]["checked"] = json!(true);
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-state-invalid"
            );
            forged = base.clone();
            forged["elements"][3]["selected"] = json!(false);
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-state-invalid"
            );
            forged = base.clone();
            forged["elements"][4]["selected"] = serde_json::Value::Null;
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-state-invalid"
            );
            forged = base.clone();
            forged["elements"][7]["controlType"] = json!("email");
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-role-invalid"
            );
            forged = base.clone();
            forged["elements"][1]["visible"] = json!("true");
            assert_eq!(check(&forged).unwrap_err(), "observation-result-invalid");
            forged = base.clone();
            forged["elements"][6]["enabled"] = serde_json::Value::Null;
            assert_eq!(check(&forged).unwrap_err(), "observation-result-invalid");
            forged = base.clone();
            forged["elements"][2]["checked"] = json!("sensitive-checkbox-data");
            assert_eq!(check(&forged).unwrap_err(), "observation-result-invalid");
            forged = base.clone();
            forged["elements"][4]["selected"] = json!("sensitive-option-value");
            assert_eq!(check(&forged).unwrap_err(), "observation-result-invalid");
            forged = base.clone();
            forged["elements"][6]["expanded"] = json!("secret-aria-attribute");
            assert_eq!(check(&forged).unwrap_err(), "observation-result-invalid");
            forged = base.clone();
            forged["elements"][1]["name"] = json!("secret-credential");
            assert_eq!(check(&forged).unwrap_err(), "observation-result-invalid");
            forged = base.clone();
            forged["elements"][1]["value"] = json!("sensitive-field-value");
            assert_eq!(check(&forged).unwrap_err(), "observation-result-invalid");
            forged = base.clone();
            forged["truncated"] = json!(false);
            assert_eq!(check(&forged).unwrap_err(), "observation-result-bounds");
        }

        #[test]
        fn production_dom_control_state_payload_stays_bounded_at_48_elements() {
            let mut maxed = json!({
                "version":2,"visited":256,"truncated":true,"omittedFields":0,
                "elements":[]
            });
            for index in 1..=PRODUCTION_DOM_MAX_ELEMENTS {
                maxed["elements"].as_array_mut().unwrap().push(json!({
                    "index":index,"role":"checkbox","depth":16,
                    "headingLevel":null,"visible":true,"enabled":false,
                    "checked":index%2==0,"selected":null,"expanded":null,
                    "controlType":"checkbox"
                }));
            }
            let valid = verify_production_dom(&maxed.to_string()).unwrap();
            assert_eq!(valid.elements.len(), PRODUCTION_DOM_MAX_ELEMENTS);
            assert!(maxed.to_string().len() < PRODUCTION_DOM_FRAME_LIMIT);
            maxed["elements"].as_array_mut().unwrap().push(json!({
                "index":49,"role":"label","depth":0,"headingLevel":null,
                "visible":true,"enabled":true,"checked":null,
                "selected":null,"expanded":null,"controlType":null
            }));
            assert_eq!(
                verify_production_dom(&maxed.to_string()).unwrap_err(),
                "observation-result-bounds"
            );
        }

        #[test]
        fn production_dom_serializes_bounded_closed_roles_without_any_secret_names() {
            let value = production_dom_case();
            let verified = verify_production_dom(&value.to_string()).unwrap();
            assert!(verified.truncated);
            assert_eq!(verified.omitted_fields, 1);
            let request = ParentDomRequest {
                version: 2,
                kind: "observe-dom".into(),
                session: NONCE.into(),
                observation_id: 1,
                page_generation: 3,
                source_id: production_dom_source_id("https://example.test/approved").unwrap(),
                #[cfg(debug_assertions)]
                debug_baseline_probe: None,
            };
            let serialized =
                serde_json::to_string(&dom_reply(&request, Some(&verified), None)).unwrap();
            let envelope: serde_json::Value = serde_json::from_str(&serialized).unwrap();
            assert_eq!(envelope["kind"], "dom-snapshot");
            assert_eq!(envelope["reason"], "ok");
            assert_eq!(envelope["terminal"], "completed");
            assert_eq!(envelope["truncated"], true);
            assert_eq!(envelope["omittedFields"], 1);
            assert_eq!(envelope["elements"].as_array().unwrap().len(), 3);
            for item in envelope["elements"].as_array().unwrap() {
                assert_eq!(item["visible"], false); // legacy fixtures default closed false
                assert_eq!(item["enabled"], false);
                assert!(item["checked"].is_null());
                assert!(item["selected"].is_null());
                assert!(item["expanded"].is_null());
                assert!(item["controlType"].is_null());
            }
            for forbidden in [
                "accessibleName",
                "ariaLabel",
                "rawHtml",
                "url",
                "value",
                "secret",
                "password",
            ] {
                assert!(!serialized.contains(forbidden), "leaked field: {forbidden}");
            }
            let denied =
                serde_json::to_value(dom_reply(&request, None, Some("page-stale"))).unwrap();
            assert_eq!(denied["terminal"], "denied");
            assert_eq!(denied["reason"], "page-stale");
            assert_eq!(denied["visited"], 0);
            assert_eq!(denied["omittedFields"], 0);
            assert!(denied["elements"].as_array().unwrap().is_empty());
        }

        #[test]
        fn production_dom_rejects_unbounded_and_unrecognized_page_supplied_fields() {
            let base = production_dom_case();
            let check = |v: &serde_json::Value| verify_production_dom(&v.to_string());
            assert!(check(&base).is_ok());
            let mut forged = base.clone();
            forged["elements"][0]["name"] = json!("unrecognizable-secret-value");
            assert!(check(&forged).is_err()); // deny ALL accessible names
            forged = base.clone();
            forged["url"] = json!("https://site/?session=unknown-secret");
            assert!(check(&forged).is_err()); // no source URL from page
            forged = base.clone();
            forged["elements"][0]["role"] = json!("input");
            assert_eq!(
                check(&forged).unwrap_err(),
                "observation-control-role-invalid"
            );
            forged = base.clone();
            forged["elements"][0]["role"] = json!("script");
            assert_eq!(check(&forged).unwrap_err(), "observation-role-denied");
            forged = base.clone();
            forged["elements"][1]["headingLevel"] = json!(8);
            assert_eq!(check(&forged).unwrap_err(), "observation-heading-invalid");
            forged = base.clone();
            forged["elements"][2]["index"] = json!(2);
            assert_eq!(check(&forged).unwrap_err(), "observation-element-bounds");
            forged = base.clone();
            forged["visited"] = json!(PRODUCTION_DOM_MAX_VISITS + 1);
            assert_eq!(check(&forged).unwrap_err(), "observation-result-bounds");
            forged = base.clone();
            forged["omittedFields"] = json!(5);
            assert_eq!(check(&forged).unwrap_err(), "observation-result-bounds");
            assert_eq!(
                verify_production_dom(&"x".repeat(PRODUCTION_DOM_FRAME_LIMIT + 1)).unwrap_err(),
                "observation-result-oversize"
            );
        }

        #[test]
        fn production_com_ack_and_page_generation_do_not_modify_fixture_v1_frames() {
            let request = BrokerRequest {
                version: 1,
                session: NONCE,
                request_id: 7,
                method: "GET",
                url: "https://example.test/resource",
                resource_class: Some("image"),
                page_generation: Some(3),
                causal_native_action_id: None,
            };
            let production = serde_json::to_value(&request).unwrap();
            assert_eq!(production["pageGeneration"], 3);
            assert_eq!(production["resourceClass"], "image");
            assert!(production.get("causalNativeActionId").is_none());
            let attested = serde_json::to_value(BrokerRequest {
                causal_native_action_id: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                ..request
            }).unwrap();
            assert_eq!(attested["causalNativeActionId"],
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            let acceptance = serde_json::to_value(&BrokerRequest {
                resource_class: None,
                page_generation: None,
                causal_native_action_id: None,
                ..request
            })
            .unwrap();
            assert!(acceptance.get("pageGeneration").is_none());
            assert!(acceptance.get("resourceClass").is_none());
            let ack = serde_json::to_value(BrokerComCompletion {
                version: 1,
                session: NONCE,
                request_id: 7,
                kind: "com-completed",
                status: 403,
                page_generation: 3,
            })
            .unwrap();
            assert_eq!(ack["kind"], "com-completed");
            assert_eq!(ack["status"], 403);
            assert_eq!(ack["pageGeneration"], production["pageGeneration"]);
            assert_eq!(ack["requestId"], production["requestId"]);
        }
    }
}

#[cfg(windows)]
fn main() {
    host::main();
}
