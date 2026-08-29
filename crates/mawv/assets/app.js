/* MAWV 只读控制台前端：无构建链、无外部依赖，仅通过 GET 调用 /api/*。 */
(function () {
  'use strict';

  var REFRESH_MS = 5000;
  var PAGE_SIZE = 50;
  var MAX_EVENTS = 1000;

  var els = {
    missionName: document.getElementById('mission-name'),
    chainPill: document.getElementById('chain-pill'),
    lastSync: document.getElementById('last-sync'),
    autoRefresh: document.getElementById('auto-refresh'),
    refreshNow: document.getElementById('refresh-now'),
    topoSub: document.getElementById('topo-mission-sub'),
    tBaseline: document.getElementById('t-baseline'),
    tAgents: document.getElementById('t-agents'),
    tMerge: document.getElementById('t-merge'),
    tCandidate: document.getElementById('t-candidate'),
    tCandidateNote: document.getElementById('t-candidate-note'),
    tGates: document.getElementById('t-gates'),
    tGatesNote: document.getElementById('t-gates-note'),
    tRuntime: document.getElementById('t-runtime'),
    tGreen: document.getElementById('t-green'),
    tFinal: document.getElementById('t-final'),
    missionBody: document.getElementById('mission-body'),
    missionHint: document.getElementById('mission-hint'),
    agentsBody: document.getElementById('agents-body'),
    agentsCount: document.getElementById('agents-count'),
    viewsBody: document.getElementById('views-body'),
    viewsCount: document.getElementById('views-count'),
    actsBody: document.getElementById('acts-body'),
    actsCount: document.getElementById('acts-count'),
    chainHead: document.getElementById('chain-head'),
    chainChecked: document.getElementById('chain-checked'),
    chainVerdict: document.getElementById('chain-verdict'),
    chainArtifacts: document.getElementById('chain-artifacts'),
    verifyBtn: document.getElementById('verify-btn'),
    exportBtn: document.getElementById('export-btn'),
    kindFilter: document.getElementById('kind-filter'),
    keyword: document.getElementById('keyword'),
    events: document.getElementById('events'),
    eventsMeta: document.getElementById('events-meta'),
    loadMore: document.getElementById('load-more'),
  };

  var state = {
    missionLabel: '',
    events: [],
    seenKinds: [],
    hasMore: true,
    loadingEvents: false,
    timer: null,
  };

  /* ---------- 工具 ---------- */

  function pick(obj) {
    if (!obj || typeof obj !== 'object') return undefined;
    for (var i = 1; i < arguments.length; i++) {
      var value = obj[arguments[i]];
      if (value !== undefined && value !== null) return value;
    }
    return undefined;
  }

  function asArray(value) {
    return Array.isArray(value) ? value : [];
  }

  function text(value, fallback) {
    if (value === undefined || value === null || value === '') return fallback || '—';
    return String(value);
  }

  function shortHash(value, len) {
    if (!value || typeof value !== 'string') return '—';
    return value.length > (len || 12) ? value.slice(0, len || 12) + '…' : value;
  }

  function fmtTime(value) {
    if (value === undefined || value === null) return '—';
    var ms = Number(value);
    if (!isFinite(ms)) return String(value);
    if (ms > 1e12) {
      /* 已是毫秒 */
    } else if (ms > 1e8) {
      ms = ms * 1000; /* 秒 -> 毫秒 */
    } else {
      return String(value);
    }
    var d = new Date(ms);
    if (isNaN(d.getTime())) return String(value);
    var pad = function (n) { return (n < 10 ? '0' : '') + n; };
    return d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate()) +
      ' ' + pad(d.getHours()) + ':' + pad(d.getMinutes()) + ':' + pad(d.getSeconds());
  }

  function el(tag, className, content) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (content !== undefined && content !== null) node.textContent = String(content);
    return node;
  }

  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function stateBlock(kind, title, detail, retry) {
    var box = el('div', 'state state-' + kind);
    if (kind === 'loading') {
      box.appendChild(el('span', 'spinner'));
      box.appendChild(document.createTextNode(title));
      return box;
    }
    box.appendChild(el('b', null, title));
    if (detail) box.appendChild(el('div', 'muted', detail));
    if (retry) {
      var btn = el('button', 'btn btn-ghost', '重试');
      btn.type = 'button';
      btn.addEventListener('click', retry);
      box.appendChild(document.createElement('br'));
      box.appendChild(btn);
    }
    return box;
  }

  function setLoading(node, label) {
    clear(node);
    node.appendChild(stateBlock('loading', label || '正在加载…'));
  }

  function setError(node, message, retry) {
    clear(node);
    node.appendChild(stateBlock('error', '加载失败', message, retry));
  }

  function setEmpty(node, title, detail) {
    clear(node);
    node.appendChild(stateBlock('empty', title, detail));
  }

  /* ---------- API ---------- */

  function api(path) {
    return fetch(path, { method: 'GET', headers: { Accept: 'application/json' } })
      .then(function (resp) {
        return resp.json().catch(function () {
          throw new Error('服务返回了非 JSON 响应（HTTP ' + resp.status + '）');
        });
      })
      .then(function (envelope) {
        if (!envelope || envelope.ok !== true) {
          var err = envelope && envelope.error;
          var message = err && err.message ? err.message : '请求失败';
          if (/unknown command.*audit\./i.test(message)) {
            message = 'daemon 版本过旧，审计 API 不可用；请先升级 mawvd 后重试';
          }
          throw new Error(message);
        }
        return envelope.result;
      });
  }

  /* ---------- 状态映射 ---------- */

  var STATUS_LABEL = {
    active: '进行中', finalized: '已定案', degraded: '已降级',
    ready: '就绪', attached: '已挂载', stopped: '已停止', closed: '已关闭',
    validating: '门控验证中', green: '已变绿', rolled_back: '已回滚',
    running: '运行中', orphaned: '孤儿', failed: '失败',
  };

  function statusTag(raw) {
    var key = String(raw || 'unknown');
    var tag = el('span', 'status-tag st-' + key, STATUS_LABEL[key] || key);
    return tag;
  }

  /* ---------- 拓扑渲染 ---------- */

  function renderTopology(snapshot) {
    var mission = pick(snapshot, 'mission') || {};
    var agents = asArray(pick(snapshot, 'agents'));
    var views = asArray(pick(snapshot, 'views'));
    var activations = asArray(pick(snapshot, 'activations'));
    var runtime = pick(snapshot, 'runtime') || {};

    els.tBaseline.textContent = shortHash(pick(mission, 'baseline'), 16);

    clear(els.tAgents);
    if (agents.length === 0) {
      els.tAgents.appendChild(el('span', 'chip chip-empty', '尚无 agent'));
    } else {
      agents.forEach(function (agent) {
        var status = pick(agent, 'status');
        var cls = status === 'ready' || status === 'attached' ? 'chip chip-ok'
          : status === 'closed' || status === 'stopped' ? 'chip' : 'chip chip-info';
        els.tAgents.appendChild(el('span', cls, text(pick(agent, 'name'), '?') + ' · ' + (STATUS_LABEL[status] || status || '—')));
      });
    }

    var steps = 0;
    var conflicts = 0;
    views.forEach(function (view) {
      steps += asArray(pick(view, 'merge_steps')).length;
      if (pick(view, 'conflicts')) conflicts += 1;
    });
    els.tMerge.textContent = views.length + ' 视图 · ' + steps + ' 步合并' + (conflicts ? ' · ' + conflicts + ' 冲突' : '');

    var activeCandidate = pick(mission, 'active_view') || pick(runtime, 'active_view') ||
      pick(mission, 'green_view') || pick(runtime, 'green_view');
    var candidate = views.find(function (view) {
      return pick(view, 'id') === activeCandidate;
    }) || latestView(views);
    if (candidate) {
      els.tCandidate.textContent = shortHash(pick(candidate, 'result_tree', 'synthetic_commit', 'id'), 16);
      els.tCandidateNote.textContent = pick(candidate, 'conflicts') ? '候选含冲突 · 不会激活' : '候选已固定成员 OID';
    } else {
      els.tCandidate.textContent = '—';
      els.tCandidateNote.textContent = '尚无候选';
    }

    renderGates(activations);

    var green = pick(mission, 'green_view') || pick(runtime, 'green_view');
    var active = pick(mission, 'active_view') || pick(runtime, 'active_view');
    var runtimeStatus = pick(runtime, 'status');
    els.tRuntime.textContent = runtimeStatus
      ? (STATUS_LABEL[runtimeStatus] || runtimeStatus) + (active ? ' · active ' + shortHash(active, 8) : '')
      : (active ? 'active ' + shortHash(active, 8) : '未启动');
    els.tGreen.textContent = 'green · ' + (green ? shortHash(green, 8) : '—');
    els.tGreen.className = green ? 'chip chip-ok' : 'chip';
    var finalized = pick(mission, 'status') === 'finalized';
    els.tFinal.textContent = 'final ref · ' + (finalized ? 'refs/mawv/integrations/' + text(pick(mission, 'name'), '?') : '未生成');
    els.tFinal.className = finalized ? 'chip chip-info' : 'chip';
  }

  function latestView(views) {
    var best = null;
    views.forEach(function (view) {
      var viewTime = Number(pick(view, 'created_at') || 0);
      var bestTime = Number(pick(best, 'created_at') || 0);
      var viewMembers = asArray(pick(view, 'members')).length;
      var bestMembers = asArray(pick(best, 'members')).length;
      if (!best || viewTime > bestTime || (viewTime === bestTime && viewMembers > bestMembers)) {
        best = view;
      }
    });
    return best;
  }

  var GATE_ORDER = ['build', 'typecheck', 'contract', 'smoke'];

  function renderGates(activations) {
    var latest = null;
    activations.forEach(function (act) {
      if (!latest || Number(pick(act, 'started_at') || 0) >= Number(pick(latest, 'started_at') || 0)) latest = act;
    });
    var runs = asArray(pick(latest, 'validation'));
    var gateNodes = els.tGates.querySelectorAll('.gate');
    gateNodes.forEach(function (gateEl) {
      var gate = gateEl.getAttribute('data-gate');
      var run = null;
      for (var i = 0; i < runs.length; i++) {
        var kind = String(pick(runs[i], 'kind') || pick(runs[i], 'name') || '').toLowerCase();
        if (kind.indexOf(gate) !== -1) { run = runs[i]; break; }
      }
      gateEl.className = 'gate ' + (run
        ? (pick(run, 'success') === true ? 'gate-pass' : 'gate-fail')
        : (latest && pick(latest, 'status') === 'validating' ? 'gate-run' : 'gate-idle'));
      gateEl.textContent = gate + (run ? (pick(run, 'success') === true ? ' ✓' : ' ✗') : '');
    });
    if (latest) {
      var status = pick(latest, 'status');
      els.tGatesNote.textContent = '最近一次激活：' + (STATUS_LABEL[status] || status || '—') +
        ' · ' + fmtTime(pick(latest, 'started_at'));
    } else {
      els.tGatesNote.textContent = '门控串行执行 · 全过才变绿';
    }
  }

  /* ---------- 主栏渲染 ---------- */

  function renderMission(snapshot) {
    var mission = pick(snapshot, 'mission');
    if (!mission) {
      setEmpty(els.missionBody, '暂无 mission 数据', 'audit.snapshot 未返回 mission 字段');
      return;
    }
    var runtime = pick(snapshot, 'runtime') || {};
    clear(els.missionBody);
    var kv = el('dl', 'kv');
    var rows = [
      ['名称', text(pick(mission, 'name'))],
      ['ID', null],
      ['状态', null],
      ['基线', null],
      ['active 视图', shortHash(pick(mission, 'active_view') || pick(runtime, 'active_view'), 12)],
      ['green 视图', shortHash(pick(mission, 'green_view') || pick(runtime, 'green_view'), 12)],
      ['运行时', null],
      ['创建时间', fmtTime(pick(mission, 'created_at'))],
    ];
    rows.forEach(function (row) {
      var wrap = el('div');
      wrap.appendChild(el('dt', null, row[0]));
      var dd = el('dd');
      if (row[0] === 'ID') dd.appendChild(el('code', 'hash hash-long', text(pick(mission, 'id'))));
      else if (row[0] === '状态') dd.appendChild(statusTag(pick(mission, 'status')));
      else if (row[0] === '基线') dd.appendChild(el('code', 'hash hash-long', text(pick(mission, 'baseline'))));
      else if (row[0] === '运行时') {
        var rs = pick(runtime, 'status');
        if (rs) dd.appendChild(statusTag(rs)); else dd.textContent = '—';
      } else dd.textContent = row[1];
      wrap.appendChild(dd);
      kv.appendChild(wrap);
    });
    els.missionBody.appendChild(kv);
    els.missionHint.textContent = 'project ' + shortHash(pick(mission, 'project_id'), 8);
  }

  function renderAgents(snapshot) {
    var agents = asArray(pick(snapshot, 'agents'));
    els.agentsCount.textContent = agents.length + ' 个 agent';
    if (agents.length === 0) {
      setEmpty(els.agentsBody, '暂无 agent', 'mission 尚未创建任何私有工作区');
      return;
    }
    clear(els.agentsBody);
    var list = el('ul', 'agent-list');
    agents.forEach(function (agent) {
      var row = el('li', 'agent-row');

      var nameBox = el('div', 'agent-name');
      nameBox.appendChild(el('b', null, text(pick(agent, 'name'), '(未命名)')));
      nameBox.appendChild(el('code', 'agent-branch', text(pick(agent, 'branch'))));
      row.appendChild(nameBox);

      var detail = el('div', 'agent-detail');
      var scopeRow = el('div', 'chip-row');
      var scopes = asArray(pick(agent, 'scopes'));
      if (scopes.length === 0) scopeRow.appendChild(el('span', 'chip chip-empty', '无 scope'));
      scopes.forEach(function (scope) { scopeRow.appendChild(el('span', 'chip chip-info', scope)); });
      detail.appendChild(scopeRow);
      var lower = el('div', null, '');
      lower.appendChild(document.createTextNode('lower '));
      lower.appendChild(el('code', null, shortHash(pick(agent, 'lower_tree'), 12)));
      lower.appendChild(document.createTextNode(' · checkpoint '));
      lower.appendChild(el('code', null, shortHash(pick(agent, 'checkpoint'), 12)));
      detail.appendChild(lower);
      row.appendChild(detail);

      var statusBox = el('div');
      statusBox.appendChild(statusTag(pick(agent, 'status')));
      row.appendChild(statusBox);

      list.appendChild(row);
    });
    els.agentsBody.appendChild(list);
  }

  function renderViews(snapshot) {
    var views = asArray(pick(snapshot, 'views'));
    var conflicts = views.filter(function (v) { return pick(v, 'conflicts'); }).length;
    els.viewsCount.textContent = views.length + ' 个视图' + (conflicts ? ' · ' + conflicts + ' 冲突' : '');
    if (views.length === 0) {
      setEmpty(els.viewsBody, '暂无合成视图', '等待 view.propose 产生第一个候选');
      return;
    }
    clear(els.viewsBody);
    var list = el('ul', 'view-list');
    views.slice().sort(function (a, b) {
      var timeDelta = Number(pick(b, 'created_at') || 0) - Number(pick(a, 'created_at') || 0);
      return timeDelta || asArray(pick(b, 'members')).length - asArray(pick(a, 'members')).length;
    }).forEach(function (view) {
      var row = el('li', 'view-row');
      var top = el('div', 'view-top');
      top.appendChild(el('code', 'view-id', shortHash(pick(view, 'id'), 12)));
      var conflicted = !!pick(view, 'conflicts');
      top.appendChild(el('span', conflicted ? 'chip chip-err' : 'chip chip-ok', conflicted ? '冲突' : '干净'));
      var members = asArray(pick(view, 'members'));
      top.appendChild(el('span', 'view-meta',
        members.length + ' 成员 · ' + fmtTime(pick(view, 'created_at')) +
        (pick(view, 'parent_view') ? ' · 父视图 ' + shortHash(pick(view, 'parent_view'), 8) : '')));
      row.appendChild(top);

      var steps = asArray(pick(view, 'merge_steps'));
      if (steps.length > 0) {
        var chain = el('div', 'merge-chain');
        steps.forEach(function (step) {
          var ok = pick(step, 'result_tree') || pick(step, 'synthetic_commit');
          chain.appendChild(el('span', 'merge-step ' + (ok ? 'merge-step-ok' : 'merge-step-conflict'),
            '#' + text(pick(step, 'ordinal'), '?') + ' ' + shortHash(pick(step, 'right_commit'), 7)));
        });
        row.appendChild(chain);
      }
      var memberNames = members.map(function (m) { return text(pick(m, 'agent_name'), '?'); }).join(' → ');
      if (memberNames) row.appendChild(el('div', 'view-meta', '合并顺序：' + memberNames));

      if (conflicted) {
        var conflicts = pick(view, 'conflicts') || {};
        var box = el('div', 'conflict-box');
        box.appendChild(el('b', null, '冲突已记录（协调器不做人工修补）'));
        var paths = asArray(pick(conflicts, 'paths'));
        if (paths.length > 0) box.appendChild(el('div', null, paths.join('、')));
        var output = pick(conflicts, 'output');
        if (output) box.appendChild(el('code', null, String(output).slice(0, 300)));
        row.appendChild(box);
      }
      list.appendChild(row);
    });
    els.viewsBody.appendChild(list);
  }

  function renderActivations(snapshot) {
    var acts = asArray(pick(snapshot, 'activations'));
    els.actsCount.textContent = acts.length + ' 次激活';
    if (acts.length === 0) {
      setEmpty(els.actsBody, '暂无激活记录', '视图通过 propose 后由 view.activate 触发门控');
      return;
    }
    clear(els.actsBody);
    var list = el('ul', 'act-list');
    acts.slice().sort(function (a, b) {
      return Number(pick(b, 'started_at') || 0) - Number(pick(a, 'started_at') || 0);
    }).forEach(function (act) {
      var row = el('li', 'act-row');
      var top = el('div', 'act-top');
      top.appendChild(el('code', 'act-view', 'view ' + shortHash(pick(act, 'view_id'), 10)));
      top.appendChild(statusTag(pick(act, 'status')));
      if (pick(act, 'previous_view')) {
        top.appendChild(el('span', 'view-meta', '回滚目标 ' + shortHash(pick(act, 'previous_view'), 8)));
      }
      top.appendChild(el('span', 'act-time', fmtTime(pick(act, 'started_at'))));
      row.appendChild(top);

      var runs = asArray(pick(act, 'validation'));
      if (runs.length > 0) {
        var gates = el('div', 'gate-row');
        runs.forEach(function (run) {
          var ok = pick(run, 'success') === true;
          var label = text(pick(run, 'name') || pick(run, 'kind'), '?') + (ok ? ' ✓' : ' ✗');
          var ms = Number(pick(run, 'duration_ms') || 0);
          if (ms > 0) label += ' ' + (ms >= 1000 ? (ms / 1000).toFixed(1) + 's' : Math.round(ms) + 'ms');
          gates.appendChild(el('span', 'gate ' + (ok ? 'gate-pass' : 'gate-fail'), label));
        });
        row.appendChild(gates);
      }
      list.appendChild(row);
    });
    els.actsBody.appendChild(list);
  }

  /* ---------- 哈希链 ---------- */

  function renderChain(snapshot) {
    var chain = pick(snapshot, 'chain') || pick(snapshot, 'audit_chain') || {};
    var head = pick(chain, 'head_hash', 'head', 'last_hash');
    var count = pick(chain, 'event_count', 'checked_events', 'checked', 'count', 'length', 'events');
    els.chainHead.textContent = head ? String(head) : '—';
    els.chainHead.title = head ? String(head) : '';
    els.chainChecked.textContent = count !== undefined ? String(count) + ' 条' : '—';
    if (pick(chain, 'artifacts') !== undefined) renderArtifacts(pick(chain, 'artifacts'));
  }

  function setChainPill(status, labelText) {
    clear(els.chainPill);
    els.chainPill.appendChild(el('i', 'dot dot-' + status));
    els.chainPill.appendChild(document.createTextNode('哈希链 · ' + labelText));
  }

  function renderArtifacts(artifacts) {
    var entries = [];
    if (Array.isArray(artifacts)) {
      entries = artifacts;
    } else if (artifacts && typeof artifacts === 'object') {
      Object.keys(artifacts).forEach(function (key) {
        var value = artifacts[key];
        if (value && typeof value === 'object') {
          entries.push(Object.assign({ name: key }, value));
        } else {
          entries.push({ name: key, current_sha256: String(value) });
        }
      });
    }
    clear(els.chainArtifacts);
    entries.forEach(function (artifact) {
      if (!artifact || typeof artifact !== 'object') return;
      var digest = pick(artifact, 'current_sha256', 'sha256', 'digest', 'hash');
      var row = el('div', 'artifact-row');
      row.appendChild(el('span', 'artifact-name', text(pick(artifact, 'name', 'path', 'kind'), 'artifact')));
      row.appendChild(el('code', 'hash artifact-hash', digest ? shortHash(String(digest), 20) : '—'));
      if (digest) row.lastChild.title = String(digest);
      row.appendChild(el('span', 'chip chip-warn', 'current_digest_only'));
      els.chainArtifacts.appendChild(row);
    });
  }

  function runVerify() {
    els.verifyBtn.disabled = true;
    setChainPill('run', '校验中…');
    clear(els.chainVerdict);
    els.chainVerdict.appendChild(el('span', 'verdict-run', '正在重算哈希链…'));
    api('/api/verify').then(function (result) {
      result = result || {};
      var overallValid = pick(result, 'ok', 'valid', 'intact');
      var chainValid = pick(result, 'chain_valid');
      var artifactsValid = pick(result, 'artifacts_current_valid');
      if (chainValid === undefined) chainValid = overallValid;
      var checked = pick(result, 'checked_events', 'checked', 'count', 'events_checked');
      var head = pick(result, 'head_hash', 'head');
      var anchorMatches = pick(result, 'head_matches_local_anchor');
      if (head) { els.chainHead.textContent = String(head); els.chainHead.title = String(head); }
      if (checked !== undefined) els.chainChecked.textContent = String(checked) + ' 条';
      renderArtifacts(pick(result, 'artifacts'));
      clear(els.chainVerdict);
      if (chainValid === true && artifactsValid !== false) {
        setChainPill('ok', '完整');
        els.chainVerdict.appendChild(el('span', 'verdict-ok',
          '链完整 ✓' + (checked !== undefined ? ' · 已重算 ' + checked + ' 条' : '') +
          (anchorMatches === true ? ' · 本地链头锚一致' : '')));
      } else if (chainValid === true) {
        setChainPill('warn', '链完整 · Artifact 异常');
        els.chainVerdict.appendChild(el('span', 'verdict-warn',
          '链完整 ✓' + (anchorMatches === true ? ' · 本地链头锚一致' : '') +
          ' · 当前 Artifact 缺失或不可解析'));
      } else {
        setChainPill('err', '破损');
        var at = pick(result, 'first_invalid_sequence', 'broken_at', 'mismatch_sequence', 'first_mismatch');
        var detail = pick(result, 'message', 'detail');
        els.chainVerdict.appendChild(el('span', 'verdict-bad',
          '链校验失败 ✗' + (at !== undefined ? ' · 首个不匹配 #' + at : '') +
          (anchorMatches === false ? ' · 本地链头锚不一致' : '') + (detail ? ' · ' + detail : '')));
      }
    }).catch(function (error) {
      setChainPill('warn', '校验失败');
      clear(els.chainVerdict);
      els.chainVerdict.appendChild(el('span', 'verdict-bad', error.message));
    }).finally(function () {
      els.verifyBtn.disabled = false;
    });
  }

  /* ---------- 审计时间线 ---------- */

  function eventSeq(event) {
    return Number(pick(event, 'sequence', 'seq', 'id') || 0);
  }

  function eventKind(event) {
    return String(pick(event, 'kind', 'event_kind', 'type') || 'unknown');
  }

  function eventSummary(event) {
    return text(pick(event, 'summary', 'message', 'action'), eventKind(event));
  }

  function eventPayload(event) {
    return pick(event, 'payload', 'details', 'data');
  }

  function kindClass(kind) {
    var first = kind.split('.')[0];
    return 'event-kind event-kind-k-' + first.replace(/[^a-z0-9_-]/gi, '');
  }

  function matchesKeyword(event, keyword) {
    if (!keyword) return true;
    var haystack = (eventSummary(event) + ' ' + eventKind(event) + ' ' +
      JSON.stringify(eventPayload(event) || '')).toLowerCase();
    return haystack.indexOf(keyword.toLowerCase()) !== -1;
  }

  function renderEvents() {
    var keyword = els.keyword.value.trim();
    clear(els.events);
    if (state.events.length === 0) {
      var li = el('li');
      li.appendChild(stateBlock('empty',
        els.kindFilter.value ? '该类型下暂无事件' : '暂无审计事件',
        els.kindFilter.value ? '尝试切换「全部类型」或清空筛选' : 'mission 产生的操作会逐条记录到哈希链'));
      els.events.appendChild(li);
    } else {
      var visible = 0;
      state.events.forEach(function (event) {
        if (!matchesKeyword(event, keyword)) return;
        visible += 1;
        var li = el('li', 'event');

        var head = el('div', 'event-head');
        head.appendChild(el('span', 'event-seq', '#' + eventSeq(event)));
        head.appendChild(el('span', 'event-summary', eventSummary(event)));
        head.appendChild(el('span', kindClass(eventKind(event)), eventKind(event)));
        li.appendChild(head);

        li.appendChild(el('div', 'event-time', fmtTime(pick(event, 'created_at', 'ts', 'time', 'timestamp'))));

        var payload = eventPayload(event);
        if (payload !== undefined) {
          var details = el('details');
          var summary = el('summary', null, '展开结构化 payload');
          details.appendChild(summary);
          details.appendChild(el('pre', null, JSON.stringify(payload, null, 2)));
          li.appendChild(details);
        }
        els.events.appendChild(li);
      });
      if (visible === 0) {
        var none = el('li');
        none.appendChild(stateBlock('empty', '已加载条目中没有匹配「' + keyword + '」的事件', '关键词只筛选当前已加载的事件'));
        els.events.appendChild(none);
      }
    }
    els.eventsMeta.textContent = '已加载 ' + state.events.length + ' 条' +
      (state.hasMore ? ' · 还有更早的事件' : ' · 已到链尾');
    els.loadMore.disabled = !state.hasMore || state.loadingEvents || state.events.length === 0;
  }

  function rememberKinds(events) {
    var changed = false;
    events.forEach(function (event) {
      var kind = eventKind(event);
      if (state.seenKinds.indexOf(kind) === -1) {
        state.seenKinds.push(kind);
        changed = true;
      }
    });
    if (changed) {
      state.seenKinds.sort();
      var current = els.kindFilter.value;
      clear(els.kindFilter);
      els.kindFilter.appendChild(el('option', null, '全部类型')).value = '';
      state.seenKinds.forEach(function (kind) {
        var opt = el('option', null, kind);
        opt.value = kind;
        els.kindFilter.appendChild(opt);
      });
      els.kindFilter.value = current;
    }
  }

  function extractEvents(result) {
    if (Array.isArray(result)) return result;
    return asArray(pick(result, 'events', 'items', 'entries'));
  }

  function loadEvents(reset) {
    if (state.loadingEvents) return Promise.resolve();
    state.loadingEvents = true;
    els.loadMore.disabled = true;
    if (reset) {
      state.events = [];
      state.hasMore = true;
      setLoading(els.events, '正在加载审计事件…');
    }
    var params = 'limit=' + PAGE_SIZE;
    if (els.kindFilter.value) params += '&kind=' + encodeURIComponent(els.kindFilter.value);
    if (!reset && state.events.length > 0) {
      var oldest = eventSeq(state.events[state.events.length - 1]);
      if (oldest > 0) params += '&before_sequence=' + oldest;
    }
    return api('/api/events?' + params).then(function (result) {
      var batch = extractEvents(result);
      batch.sort(function (a, b) { return eventSeq(b) - eventSeq(a); });
      if (batch.length < PAGE_SIZE) state.hasMore = false;
      var known = {};
      state.events.forEach(function (event) { known[eventSeq(event)] = true; });
      batch.forEach(function (event) {
        if (!known[eventSeq(event)]) state.events.push(event);
      });
      state.events.sort(function (a, b) { return eventSeq(b) - eventSeq(a); });
      if (state.events.length > MAX_EVENTS) {
        state.events.length = MAX_EVENTS;
        state.hasMore = true;
      }
      rememberKinds(state.events);
      renderEvents();
    }).catch(function (error) {
      if (reset) setError(els.events, error.message, function () { loadEvents(true); });
      else {
        els.eventsMeta.textContent = '加载失败：' + error.message;
      }
      state.hasMore = state.events.length > 0 ? state.hasMore : false;
    }).finally(function () {
      state.loadingEvents = false;
      els.loadMore.disabled = !state.hasMore || state.events.length === 0;
    });
  }

  function refreshNewEvents() {
    /* 自动刷新时只补齐比当前最新 sequence 更新的条目，不打断浏览位置 */
    if (state.events.length === 0 || els.kindFilter.value) return loadEvents(true);
    var newest = eventSeq(state.events[0]);
    var params = 'limit=' + PAGE_SIZE;
    if (els.kindFilter.value) params += '&kind=' + encodeURIComponent(els.kindFilter.value);
    return api('/api/events?' + params).then(function (result) {
      var fresh = extractEvents(result).filter(function (event) { return eventSeq(event) > newest; });
      if (fresh.length > 0) {
        state.events = fresh.concat(state.events);
        state.events.sort(function (a, b) { return eventSeq(b) - eventSeq(a); });
        rememberKinds(fresh);
        renderEvents();
      }
    }).catch(function () { /* 静默：下个周期重试 */ });
  }

  /* ---------- 快照 ---------- */

  function loadSnapshot() {
    return api('/api/snapshot').then(function (snapshot) {
      snapshot = snapshot || {};
      var mission = pick(snapshot, 'mission') || {};
      state.missionLabel = text(pick(mission, 'name'), text(pick(mission, 'id'), '未知'));
      els.missionName.textContent = state.missionLabel;
      els.topoSub.textContent = 'mission ' + state.missionLabel;
      document.title = 'MAWV 控制台 · ' + state.missionLabel;
      renderTopology(snapshot);
      renderMission(snapshot);
      renderAgents(snapshot);
      renderViews(snapshot);
      renderActivations(snapshot);
      renderChain(snapshot);
      var now = new Date();
      var pad = function (n) { return (n < 10 ? '0' : '') + n; };
      els.lastSync.textContent = pad(now.getHours()) + ':' + pad(now.getMinutes()) + ':' + pad(now.getSeconds());
    }).catch(function (error) {
      els.missionName.textContent = '连接失败';
      setError(els.missionBody, error.message, loadSnapshot);
      setError(els.agentsBody, error.message, loadSnapshot);
      setError(els.viewsBody, error.message, loadSnapshot);
      setError(els.actsBody, error.message, loadSnapshot);
    });
  }

  /* ---------- 导出 ---------- */

  function exportAudit() {
    els.exportBtn.disabled = true;
    els.exportBtn.textContent = '导出中…';
    api('/api/export').then(function (result) {
      var blob = new Blob([JSON.stringify(result, null, 2)], { type: 'application/json' });
      var url = URL.createObjectURL(blob);
      var a = document.createElement('a');
      a.href = url;
      var stamp = new Date().toISOString().replace(/[:.]/g, '-');
      var safeMission = String(state.missionLabel || 'mission')
        .replace(/[^A-Za-z0-9._-]+/g, '-')
        .replace(/^-+|-+$/g, '')
        .slice(0, 64) || 'mission';
      a.download = 'mawv-audit-' + safeMission + '-' + stamp + '.json';
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      setTimeout(function () { URL.revokeObjectURL(url); }, 5000);
    }).catch(function (error) {
      window.alert('导出失败：' + error.message);
    }).finally(function () {
      els.exportBtn.disabled = false;
      els.exportBtn.textContent = '导出 JSON';
    });
  }

  /* ---------- 自动刷新 ---------- */

  function tick() {
    loadSnapshot().then(refreshNewEvents);
  }

  function applyAutoRefresh() {
    if (state.timer) {
      clearInterval(state.timer);
      state.timer = null;
    }
    if (els.autoRefresh.checked) state.timer = setInterval(tick, REFRESH_MS);
  }

  /* ---------- 启动 ---------- */

  els.verifyBtn.addEventListener('click', runVerify);
  els.exportBtn.addEventListener('click', exportAudit);
  els.loadMore.addEventListener('click', function () { loadEvents(false); });
  els.refreshNow.addEventListener('click', tick);
  els.autoRefresh.addEventListener('change', applyAutoRefresh);
  els.kindFilter.addEventListener('change', function () { loadEvents(true); });
  els.keyword.addEventListener('input', renderEvents);
  document.addEventListener('visibilitychange', function () {
    if (!document.hidden && els.autoRefresh.checked) tick();
  });

  loadSnapshot();
  loadEvents(true);
  applyAutoRefresh();
})();
