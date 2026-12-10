// The report's page: its tabs, the topic filter, the chosen pull request,
// and the views drawn in their tabs (the work graph, the overlap of
// duplicates, the dependency tree and the reach map), from the data in
// #views-data. What each view holds and folds is decided in Rust
// (src/views.rs), for the whole backlog and for each topic; this lays it
// out and draws it. The tables are in the page already and are only
// shown or hidden here. A plain script, not a module, so the page works
// opened from disk. Text from the data only ever becomes text nodes,
// never markup.
(function () {
  'use strict';
  const dataNode = document.getElementById('views-data');
  const controls = document.getElementById('controls');
  const nav = document.querySelector('nav.tabs');
  if (!dataNode || !controls || !nav) return;
  const V = JSON.parse(dataNode.textContent);

  const TABS = [...document.querySelectorAll('main > section.tab')].map((sec) => sec.id);
  const LANES = Object.keys(V.lanes);
  // Links of the step 8 page, #pr=N&view=tree, still open their view.
  const OLD_VIEWS = { graph: 'graph', overlap: 'duplicates', tree: 'stacks', reach: 'reach' };
  const apps = {
    graph: ['app-graph', graphView],
    duplicates: ['app-duplicates', overlapView],
    stacks: ['app-stacks', treeView],
    reach: ['app-reach', reachView],
    together: ['app-together', togetherView],
  };
  const tagged = [...document.querySelectorAll('[data-topics]')];
  // A problem's issues, each shown only under its own topics.
  const issueTagged = [...document.querySelectorAll('[data-issue-topics]')];
  const counted = [...document.querySelectorAll('nav.tabs .count, .shown')];
  const firstOnly = [...document.querySelectorAll('[data-first]')];
  const tallies = [...document.querySelectorAll('.tally')];
  for (const c of counted) c.dataset.total = c.textContent;
  const state = {
    tab: 'overview',
    topic: null,
    lane: null, // the lane the review order shows; by default the chosen PR's
    pr: null,
    open: new Set(), // graph folds expanded
    allGroups: false,
    overlap: null,
    region: null,
    upset: new Set(), // UpSets with every intersection shown
    tree: new Set(), // tree nodes with every child shown
    code: new Set(), // reach map folds expanded
  };

  // Building elements.

  const SVGNS = 'http://www.w3.org/2000/svg';
  function set(e, attrs) {
    for (const k in attrs || {}) {
      const v = attrs[k];
      if (v == null || v === false) continue;
      if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
      else e.setAttribute(k, v === true ? '' : String(v));
    }
  }
  function add(e, kids) {
    for (const k of kids.flat(Infinity)) {
      if (k == null || k === false) continue;
      e.append(k instanceof Node ? k : document.createTextNode(String(k)));
    }
    return e;
  }
  function h(tag, attrs, ...kids) {
    const e = document.createElement(tag);
    set(e, attrs);
    return add(e, kids);
  }
  function s(tag, attrs, ...kids) {
    const e = document.createElementNS(SVGNS, tag);
    set(e, attrs);
    return add(e, kids);
  }
  // A focusable SVG element that acts like a button.
  function clickable(e, label, act) {
    set(e, { tabindex: 0, role: 'button', 'aria-label': label });
    e.append(s('title', {}, label));
    e.addEventListener('click', act);
    e.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter' || ev.key === ' ') {
        ev.preventDefault();
        act();
      }
    });
    return e;
  }

  // Words.

  const pr = (n) => V.prs[n];
  const plural = (n, word) => n + ' ' + word + (n === 1 ? '' : 's');
  const letter = (tier) => tier.charAt(0).toUpperCase();
  const capital = (word) => word.charAt(0).toUpperCase() + word.slice(1);
  const numbered = (ns) => ns.map((n) => '#' + n).join(', ');
  function short(text, max) {
    return text.length > max ? text.slice(0, max - 3) + '...' : text;
  }
  function lines(n) {
    if (n >= 10000) return Math.round(n / 1000) + 'k lines';
    if (n >= 1000) return (n / 1000).toFixed(1) + 'k lines';
    return plural(n, 'line');
  }
  function minutes(m) {
    return m < 60 ? m + ' min' : (m / 60).toFixed(1) + ' h';
  }
  function and(words) {
    if (words.length < 2) return words.join('');
    return words.slice(0, -1).join(', ') + ' and ' + words[words.length - 1];
  }
  function types(d) {
    if (!d.types.length) return 'no type';
    return d.types[0] + (d.types.length > 1 ? ' +' + (d.types.length - 1) : '');
  }
  function badge(tier) {
    return h('span', { class: 'tier ' + tier, title: tier + ' risk' }, h('b', {}, letter(tier)));
  }

  // The topic filter: the views of a topic are built in Rust; the tables'
  // rows say which topics they are shown under.

  const topicView = () => (state.topic ? V.topics.find((t) => t.name === state.topic) : null);
  const G = () => (topicView() || V).graph;
  const T = () => (topicView() || V).tree;
  // PRs a lane holds, of the topic: a lane's tree can hold others, stacked
  // on its PRs.
  const L = () => (topicView() || V).lanes;
  const inTopic = (n) => !state.topic || pr(n).topics.includes(state.topic);
  const has = (topics) => !state.topic || topics.split(' ').includes(state.topic);
  const shows = (el) => has(el.dataset.topics);
  // An entry counts as one, and a problem as the issues it shows.
  const weight = (el) => {
    const issues = el.querySelectorAll('[data-issue-topics]');
    return issues.length ? [...issues].filter((p) => !p.hidden).length : 1;
  };

  function filter() {
    for (const el of tagged) el.hidden = !shows(el);
    for (const el of issueTagged) el.hidden = !has(el.dataset.issueTopics);
    // The overview's lists hold the first few of each topic: they show
    // the first few the filter leaves, and their counts are the topic's.
    for (const list of firstOnly) {
      const first = Number(list.dataset.first);
      let left = first;
      for (const li of list.querySelectorAll('li[data-topics]')) {
        if (li.hidden) continue;
        if (left > 0) left--;
        else li.hidden = true;
      }
      list.querySelector('li.empty').hidden = left < first;
    }
    for (const t of tallies) {
      const of = {};
      for (const pair of t.dataset.byTopic.split(' ').filter(Boolean)) {
        const at = pair.lastIndexOf('=');
        of[pair.slice(0, at)] = pair.slice(at + 1);
      }
      t.textContent = state.topic ? of[state.topic] || '0' : t.dataset.all;
    }
    for (const c of counted) {
      const where = c.closest('nav') ? document.getElementById(c.parentNode.hash.slice(1)) : c.closest('section');
      const n = [...where.querySelectorAll('[data-topics]')]
        .filter((el) => !el.hidden)
        .reduce((sum, el) => sum + weight(el), 0);
      c.textContent = state.topic && !c.closest('nav') ? n + ' of ' + c.dataset.total : String(n);
    }
  }

  // State, kept in the URL: #tab=graph&topic=core-training&pr=3668.

  function readHash() {
    let hash = location.hash.slice(1);
    try {
      hash = decodeURIComponent(hash);
    } catch (e) {
      // Not percent-encoded as it should be: read it as it is.
    }
    const target = /^[\w-]+$/.test(hash) ? document.getElementById(hash) : null;
    if (target) {
      // A link to a part of the page: a tab, a lane, a row or a cluster.
      // Its tab opens, and the filter is dropped if it hides it.
      const tab = target.closest('section.tab');
      if (tab) state.tab = tab.id;
      const lane = target.closest('section.lane');
      if (lane) state.lane = lane.id.slice('lane-'.length);
      const item = target.closest('[data-topics]');
      const issue = target.closest('[data-issue-topics]');
      if ((item && !shows(item)) || (issue && !has(issue.dataset.issueTopics))) setTopic(null, false);
      const row = /^pr-(\d+)$/.exec(hash);
      if (row && pr(row[1])) choose(Number(row[1]));
      // A term of a glossary the reader closed: open it, or it has no box.
      for (let d = target.closest('details'); d; d = d.parentElement.closest('details')) d.open = true;
      writeHash();
      render();
      if (target === tab) window.scrollTo(0, 0);
      else showRow(target);
      return;
    }
    const params = new URLSearchParams(hash);
    const tab = params.get('tab') || OLD_VIEWS[params.get('view')] || (params.get('pr') ? 'graph' : 'overview');
    state.tab = TABS.includes(tab) ? tab : 'overview';
    const topic = params.get('topic');
    setTopic(V.topics.some((t) => t.name === topic) ? topic : null, false);
    state.lane = LANES.includes(params.get('lane')) ? params.get('lane') : null;
    const n = Number(params.get('pr'));
    state.pr = null;
    if (n && pr(n)) choose(n);
    writeHash();
    render();
    // A link to a row of the review order, as the address bar holds it.
    const row = state.tab === 'review' && state.pr && document.getElementById('pr-' + state.pr);
    if (row && !row.hidden) showRow(row);
  }
  // Shows a part of the page; a row in its table's box, the box below the
  // bar with its header showing, and the row in the middle of it, or, if
  // it is too tall for that, just below the header. Anything else is in
  // the middle of the window, or, if too tall, just below the bar.
  function showRow(target) {
    const box = target.closest('.scroll');
    if (!box) {
      const room = window.innerHeight - parseFloat(getComputedStyle(target).scrollMarginTop || 0);
      target.scrollIntoView({ block: target.offsetHeight > room ? 'start' : 'center' });
      return;
    }
    box.scrollIntoView({ block: 'start' });
    const head = box.querySelector('thead');
    const below = head ? head.offsetHeight : 0;
    const at = target.getBoundingClientRect().top - box.getBoundingClientRect().top;
    box.scrollTop += at - Math.max(below, (box.clientHeight - target.offsetHeight) / 2);
  }
  // The tab is always written with the rest: #pr=N alone is a step 8
  // link, to the work graph.
  function writeHash() {
    const parts = [];
    if (state.topic) parts.push('topic=' + encodeURIComponent(state.topic));
    if ((state.tab === 'review' || state.tab === 'together') && state.lane) parts.push('lane=' + state.lane);
    if (state.pr) parts.push('pr=' + state.pr);
    if (state.tab !== 'overview' || parts.length) parts.unshift('tab=' + state.tab);
    const hash = parts.length ? '#' + parts.join('&') : location.pathname + location.search;
    history.replaceState(null, '', hash);
  }

  // A chosen PR is always in the filter: choosing one outside it drops it.
  function choose(n) {
    if (!inTopic(n)) setTopic(null, false);
    state.pr = n;
    state.overlap = null;
    state.region = null;
    revealGraph(n);
    revealTree(n);
  }
  function select(n) {
    choose(n);
    writeHash();
    render();
    const box = document.querySelector('#app-stacks .tree-box');
    const row = box && box.querySelector('.row.selected');
    if (row) box.scrollTop = row.offsetTop - box.clientHeight / 2;
  }
  function clear() {
    state.pr = null;
    writeHash();
    render();
  }
  // A new filter starts its views folded, and keeps the chosen PR if it
  // is in the topic.
  function setTopic(topic, draw = true) {
    if (topic === state.topic) return;
    state.topic = topic || null;
    state.open.clear();
    state.allGroups = false;
    state.tree.clear();
    state.overlap = null;
    state.region = null;
    if (state.pr && !inTopic(state.pr)) state.pr = null;
    if (state.pr) {
      revealGraph(state.pr);
      revealTree(state.pr);
    }
    if (draw) {
      writeHash();
      render();
    }
  }
  function showTab(tab) {
    state.tab = tab;
    writeHash();
    render();
    window.scrollTo(0, 0);
  }

  function render() {
    for (const id of TABS) document.getElementById(id).hidden = id !== state.tab;
    for (const a of nav.querySelectorAll('a')) {
      if (a.hash === '#' + state.tab) a.setAttribute('aria-current', 'page');
      else a.removeAttribute('aria-current');
    }
    filter();
    for (const row of document.querySelectorAll('tr.chosen')) row.classList.remove('chosen');
    const row = state.pr && document.getElementById('pr-' + state.pr);
    if (row) row.classList.add('chosen');
    drawControls();
    if (state.tab === 'review') drawLanes();
    const app = apps[state.tab];
    const box = app && document.getElementById(app[0]);
    if (!box) return;
    const scroll = {};
    for (const b of box.querySelectorAll('[data-scroll]')) scroll[b.dataset.scroll] = [b.scrollTop, b.scrollLeft];
    box.hidden = false;
    box.replaceChildren();
    add(box, [app[1]()]);
    for (const b of box.querySelectorAll('[data-scroll]')) {
      const at = scroll[b.dataset.scroll];
      if (at) [b.scrollTop, b.scrollLeft] = at;
    }
  }

  // The controls under the tabs: the topic, finding a PR, and the chosen
  // one. Built once, so typing in them is not interrupted.

  const topicPicker = h('select', { id: 'topic', onchange: (e) => setTopic(e.target.value) },
    h('option', { value: '' }, 'All topics'),
    V.topics.map((t) => h('option', { value: t.name },
      t.name + ' (' + plural(t.changes, 'PR') + ', ' + plural(t.issues, 'issue') + ')')));
  const finder = h('input', {
    id: 'find', type: 'search', list: 'pr-list', size: 30, placeholder: '#number or words of a title',
    onchange: (e) => find(e.target.value),
  });
  const prList = h('datalist', { id: 'pr-list' });
  const status = h('div', { class: 'status' });
  let listed = undefined;
  function find(text) {
    const want = text.trim().toLowerCase();
    if (!want) return;
    const number = /^#?(\d+)\b/.exec(want);
    const all = Object.keys(V.prs).map(Number);
    const n = number && pr(number[1]) ? Number(number[1])
      : all.find((m) => inTopic(m) && pr(m).title.toLowerCase().includes(want)) ||
        all.find((m) => pr(m).title.toLowerCase().includes(want));
    if (n) select(n);
  }

  function drawControls() {
    if (controls.hidden) {
      controls.append(
        h('label', {}, 'Topic ', topicPicker),
        h('label', {}, 'Find a pull request ', finder),
        prList, status);
      controls.hidden = false;
    }
    topicPicker.value = state.topic || '';
    if (listed !== state.topic) {
      listed = state.topic;
      prList.replaceChildren(...Object.keys(V.prs).filter(inTopic).map((n) =>
        h('option', { value: '#' + n + ' ' + pr(n).title })));
    }
    const parts = [];
    const t = topicView();
    if (t) {
      parts.push(h('p', { class: 'filtered' },
        'Showing only ', h('b', {}, t.name), ': ', plural(t.changes, 'pull request'), ' of ',
        Object.keys(V.prs).length, ' and ', plural(t.issues, 'issue'), ' of ', Object.keys(V.issues).length, '. ',
        h('button', { type: 'button', class: 'link', onclick: () => setTopic(null) }, 'Show all topics')));
    }
    if (state.pr) {
      const d = pr(state.pr);
      parts.push(h('p', { class: 'selection' },
        badge(d.tier), ' ', h('a', { href: d.url }, '#' + state.pr), ' ', d.title,
        h('small', {},
          d.lane + ' lane, ' + d.rank + ' of ' + V.lanes[d.lane] +
          (d.waiting ? ', waiting: ' + d.waiting.join(', ') : '') + '; ' + d.tier + ' risk; ' +
          plural(d.votes, 'vote') + '; ' + lines(d.lines) + ', about ' + minutes(d.minutes) + ' to review',
          d.topics.length ? '; ' + d.topics.join(', ') : '', '. ',
          h('a', { href: '#pr-' + state.pr }, 'Its row in the review order'), ', or ',
          h('button', { type: 'button', class: 'link', onclick: clear }, 'choose none'), '.')));
    }
    status.replaceChildren(...parts);
  }

  // The review order: one lane at a time.

  function drawLanes() {
    const sections = [...document.querySelectorAll('section.lane')];
    const count = (sec) => [...sec.querySelectorAll('tr[data-topics]')].filter((r) => !r.hidden).length;
    const counts = Object.fromEntries(sections.map((sec) => [sec.id.slice('lane-'.length), count(sec)]));
    let lane = state.lane || (state.pr && pr(state.pr).lane);
    if (!LANES.includes(lane)) lane = LANES.find((l) => counts[l] > 0) || LANES[0];
    for (const sec of sections) sec.hidden = sec.id !== 'lane-' + lane;
    document.getElementById('lanes').replaceChildren(h('div', { class: 'lane-picker', role: 'tablist', 'aria-label': 'Lanes' },
      LANES.map((l) => h('button', {
        type: 'button', role: 'tab', 'aria-selected': String(l === lane),
        onclick: () => { state.lane = l; writeHash(); render(); },
      }, capital(l) + ' ', h('span', { class: 'count' }, counts[l])))));
  }

  // Tabs and topic links keep the chosen PR, which following their href
  // alone would drop.
  document.addEventListener('click', (ev) => {
    if (ev.defaultPrevented || ev.button !== 0 || ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey) return;
    const a = ev.target.closest('a');
    if (!a) return;
    if (a.dataset.topic) {
      ev.preventDefault();
      state.tab = 'review';
      setTopic(a.dataset.topic, false);
      showTab('review');
    } else if (a.parentNode === nav) {
      ev.preventDefault();
      showTab(a.hash.slice(1));
    }
  });

  // 1. The work graph: groups of connected work, each laid out in layers
  // from left to right, bases first and issues last.

  const W = 176, H = 40, GX = 76, GY = 18, PAD = 12, GAP = 24;

  function revealGraph(n) {
    const id = 'pr-' + n;
    G().groups.forEach((g, i) => {
      const node = g.nodes.find((x) => x.id === id);
      if (!node) return;
      if (i >= G().shown) state.allGroups = true;
      if (node.fold) state.open.add(node.fold);
    });
  }

  function layout(group) {
    const closed = new Set(group.folds.filter((f) => !state.open.has(f.id)).map((f) => f.id));
    const rep = {};
    const byId = {};
    for (const n of group.nodes) {
      byId[n.id] = n;
      rep[n.id] = n.fold && closed.has(n.fold) ? n.fold : n.id;
    }
    const nodes = new Map();
    for (const n of group.nodes) {
      if (rep[n.id] === n.id) {
        nodes.set(n.id, { id: n.id, kind: n.issue ? 'issue' : 'pr', number: n.number, cluster: n.cluster });
      }
    }
    for (const f of group.folds) {
      if (!closed.has(f.id)) continue;
      const clusters = new Set(f.hides.map((id) => byId[id].cluster));
      const cluster = clusters.size === 1 ? [...clusters][0] : null;
      nodes.set(f.id, { id: f.id, kind: 'fold', fold: f, cluster: cluster });
    }

    // Edges between what is shown, through the folds.
    const edges = [];
    const seen = new Set();
    const labels = {};
    for (const e of group.edges) {
      const a = rep[e.from], b = rep[e.to];
      if (a === b || seen.has(a + ' ' + b)) continue;
      seen.add(a + ' ' + b);
      edges.push({ from: a, to: b, kind: e.kind });
      if (e.label && nodes.get(b).kind === 'pr' && !(b in labels)) labels[b] = e.label;
    }

    // Layers: the longest path from a node with no base, broken off after
    // as many passes as there are nodes in case bad data makes a cycle.
    const layer = new Map([...nodes.keys()].map((id) => [id, 0]));
    const flowing = edges.filter((e) => nodes.get(e.to).kind !== 'issue');
    for (let pass = 0; pass < nodes.size; pass++) {
      let moved = false;
      for (const e of flowing) {
        const l = layer.get(e.from) + 1;
        if (l > layer.get(e.to) && l < nodes.size) {
          layer.set(e.to, l);
          moved = true;
        }
      }
      if (!moved) break;
    }
    const linked = (id) => edges.some((e) => e.from === id || e.to === id);
    for (const [id, n] of nodes) {
      if (n.kind !== 'fold' || n.cluster == null || linked(id)) continue;
      const mates = [...nodes.values()].filter((m) => m !== n && m.cluster === n.cluster);
      if (mates.length) layer.set(id, Math.min(...mates.map((m) => layer.get(m.id))));
    }
    let last = -1;
    for (const [id, n] of nodes) if (n.kind !== 'issue') last = Math.max(last, layer.get(id));
    for (const [id, n] of nodes) if (n.kind === 'issue') layer.set(id, last + 1);

    // A long edge passes through a slot in each layer between its ends, so
    // it is routed around the nodes there.
    const segments = [];
    let dummies = 0;
    for (const e of edges) {
      e.chain = [e.from];
      for (let l = layer.get(e.from) + 1; l < layer.get(e.to); l++) {
        const id = 'through-' + dummies++;
        nodes.set(id, { id: id, kind: 'through', cluster: null, number: 0 });
        layer.set(id, l);
        e.chain.push(id);
      }
      e.chain.push(e.to);
      for (let i = 1; i < e.chain.length; i++) segments.push([e.chain[i - 1], e.chain[i]]);
    }

    // Order within each layer: by the mean place of each node's neighbours,
    // keeping a cluster's members together.
    const columns = [];
    for (const [id, l] of layer) (columns[l] = columns[l] || []).push(id);
    for (let i = 0; i < columns.length; i++) columns[i] = columns[i] || [];
    const key = (id) => {
      const n = nodes.get(id);
      return [n.cluster == null ? 1e9 : n.cluster, { pr: 0, issue: 0, fold: 1, through: 2 }[n.kind], n.number];
    };
    const cmp = (a, b) => {
      const x = key(a), y = key(b);
      for (let i = 0; i < x.length; i++) if (x[i] !== y[i]) return x[i] - y[i];
      return 0;
    };
    const together = (col) => {
      const out = [];
      const done = new Set();
      for (const id of col) {
        const c = nodes.get(id).cluster;
        if (c == null) out.push(id);
        else if (!done.has(c)) {
          done.add(c);
          for (const m of col) if (nodes.get(m).cluster === c) out.push(m);
        }
      }
      col.splice(0, col.length, ...out);
    };
    const pos = new Map();
    for (const col of columns) {
      col.sort(cmp);
      together(col);
      col.forEach((id, i) => pos.set(id, i));
    }
    const neighbours = (id) => segments
      .filter(([a, b]) => a === id || b === id)
      .map(([a, b]) => (a === id ? b : a))
      .filter((m) => layer.get(m) !== layer.get(id));
    for (let sweep = 0; sweep < 4; sweep++) {
      const order = sweep % 2 === 0 ? columns.slice(1) : columns.slice(0, -1).reverse();
      for (const col of order) {
        const bary = new Map(col.map((id) => {
          const ns = neighbours(id);
          return [id, ns.length ? ns.reduce((a, m) => a + pos.get(m), 0) / ns.length : pos.get(id)];
        }));
        col.sort((a, b) => bary.get(a) - bary.get(b) || cmp(a, b));
        together(col);
        col.forEach((id, i) => pos.set(id, i));
      }
    }

    // Columns are centred on the tallest; a slot for an edge is short.
    const size = (id) => (nodes.get(id).kind === 'through' ? 6 : H);
    const heights = columns.map((col) => col.reduce((a, id) => a + size(id) + GY, -GY));
    const tall = Math.max(...heights);
    const at = new Map();
    columns.forEach((col, l) => {
      let y = PAD + (tall - heights[l]) / 2;
      for (const id of col) {
        at.set(id, { x: PAD + l * (W + GX), y: y });
        y += size(id) + GY;
      }
    });
    return {
      nodes, edges, labels, at, layer,
      w: 2 * PAD + columns.length * (W + GX) - GX,
      h: 2 * PAD + tall,
    };
  }

  function graphView() {
    const graph = G();
    const groups = state.allGroups ? graph.groups : graph.groups.slice(0, graph.shown);
    const laid = groups.map(layout);
    const width = Math.max(640, document.getElementById('app-graph').clientWidth - 8);
    let x = 0, y = 0, rowH = 0, right = 0;
    const placed = [];
    for (const g of laid) {
      if (x > 0 && x + g.w > width) {
        x = 0;
        y += rowH + GAP;
        rowH = 0;
      }
      placed.push({ g, x, y });
      x += g.w + GAP;
      right = Math.max(right, x - GAP);
      rowH = Math.max(rowH, g.h);
    }
    const extras = [];
    const hidden = graph.groups.slice(groups.length);
    if (hidden.length) {
      const prs = hidden.reduce((a, g) => a + g.prs, 0);
      extras.push({
        label: '... ' + plural(hidden.length, 'more group') + ' of connected work, ' + plural(prs, 'PR'),
        act: () => { state.allGroups = true; render(); },
      });
    }
    if (graph.independent) {
      // They open the review order at the first lane that holds one.
      const linked = new Set(graph.groups.flatMap((g) => g.nodes.filter((n) => !n.issue).map((n) => n.number)));
      const lane = LANES.find((l) => Object.keys(V.prs).some((n) => V.prs[n].lane === l && inTopic(n) && !linked.has(Number(n))));
      extras.push({
        label: '... ' + plural(graph.independent, 'independent PR') + ', in the review order',
        act: () => { state.lane = lane; showTab('review'); },
      });
    }
    if (!placed.length && !extras.length) return h('p', { class: 'note' }, 'Nothing to show.');
    const EW = 330;
    const extraY = placed.length ? y + rowH + GAP : 0;
    const height = extras.length ? extraY + H : y + rowH;
    const total = Math.max(right, extras.length * (EW + GAP) - GAP);

    const svg = s('svg', {
      class: 'graph', width: total, height: height, viewBox: '0 0 ' + total + ' ' + height,
      role: 'group', 'aria-label': 'Work graph',
    }, s('defs', {}, s('marker', {
      id: 'arrow', viewBox: '0 0 10 10', refX: 10, refY: 5, markerWidth: 7, markerHeight: 7,
      orient: 'auto-start-reverse',
    }, s('path', { d: 'M0,0 L10,5 L0,10 z', class: 'arrowhead' }))));
    for (const { g, x, y } of placed) svg.append(s('g', { transform: 'translate(' + x + ',' + y + ')' }, drawGroup(g)));
    extras.forEach((e, i) => {
      const node = s('g', { class: 'node fold', transform: 'translate(' + i * (EW + GAP) + ',' + extraY + ')' },
        s('rect', { class: 'box', width: EW, height: H, rx: 5 }),
        s('text', { x: EW / 2, y: H / 2 + 4, 'text-anchor': 'middle' }, e.label));
      svg.append(clickable(node, e.label, e.act));
    });

    const anyOpen = state.open.size > 0 || state.allGroups;
    return [
      h('p', { class: 'note' },
        'A solid arrow is labeled with the commits the PR adds to its base; a dashed one gives the issue\'s votes to the PR. ',
        anyOpen ? h('button', {
          type: 'button', class: 'link',
          onclick: () => { state.open.clear(); state.allGroups = false; render(); },
        }, 'Fold all') : null),
      h('div', { class: 'scrollbox', 'data-scroll': 'graph' }, svg),
    ];
  }

  function drawGroup(L) {
    const parts = [s('rect', { class: 'group', x: 0, y: 0, width: L.w, height: L.h, rx: 8 })];
    // A box around a cluster's members in each layer: a cluster across
    // layers would box other nodes in.
    const boxes = new Map();
    for (const [id, n] of L.nodes) {
      if (n.cluster == null) continue;
      const p = L.at.get(id);
      const key = n.cluster + ' ' + L.layer.get(id);
      const b = boxes.get(key) || { cluster: n.cluster, x0: p.x, y0: Infinity, y1: -Infinity };
      b.y0 = Math.min(b.y0, p.y);
      b.y1 = Math.max(b.y1, p.y + H);
      boxes.set(key, b);
    }
    for (const b of boxes.values()) {
      parts.push(s('rect', {
        class: 'cluster', x: b.x0 - 6, y: b.y0 - 6, width: W + 12, height: b.y1 - b.y0 + 12, rx: 7,
      }, s('title', {}, 'Cluster ' + (b.cluster + 1) + ': alike work')));
    }
    for (const e of L.edges) {
      const points = e.chain.map((id) => L.at.get(id));
      const a = points[0], b = points[points.length - 1];
      let x = a.x + W, y = a.y + H / 2;
      let d = 'M' + x + ',' + y;
      const curve = (x2, y2) => {
        const mx = (x + x2) / 2;
        d += ' C' + mx + ',' + y + ' ' + mx + ',' + y2 + ' ' + x2 + ',' + y2;
        x = x2;
        y = y2;
      };
      if (b.x > x) {
        for (const p of points.slice(1, -1)) {
          curve(p.x, p.y + 3);
          d += ' L' + (p.x + W) + ',' + y;
          x = p.x + W;
        }
        curve(b.x - 1, b.y + H / 2);
      } else {
        // Into the same layer or back: a loop below, for a cycle.
        d += ' C' + (x + 50) + ',' + (y + 70) + ' ' + (b.x - 50) + ',' + (b.y + H / 2 + 70) + ' ' + (b.x - 1) + ',' + (b.y + H / 2);
      }
      parts.push(s('path', { class: 'edge ' + e.kind, d: d, 'marker-end': 'url(#arrow)' }));
    }
    for (const id in L.labels) {
      const p = L.at.get(id);
      parts.push(s('text', { class: 'edge-label', x: p.x - 8, y: p.y - 3, 'text-anchor': 'end' }, L.labels[id]));
    }
    for (const [id, n] of L.nodes) if (n.kind !== 'through') parts.push(drawNode(n, L.at.get(id)));
    return parts;
  }

  function drawNode(n, p) {
    const selected = n.kind === 'pr' && n.number === state.pr;
    const g = s('g', { class: 'node ' + n.kind + (selected ? ' selected' : ''), transform: 'translate(' + p.x + ',' + p.y + ')' });
    g.append(s('rect', { class: 'box', width: W, height: H, rx: n.kind === 'issue' ? H / 2 : 5 }));
    if (n.kind === 'pr') {
      const d = pr(n.number);
      add(g, [
        s('rect', { class: 'badge ' + d.tier, x: 6, y: 5, width: 16, height: 16, rx: 3 }),
        s('text', { class: 'badge-letter', x: 14, y: 17, 'text-anchor': 'middle' }, letter(d.tier)),
        s('text', { class: 'strong', x: 28, y: 17 }, '#' + n.number + (d.draft ? ' draft' : '')),
        d.votes ? s('text', { class: 'votes', x: W - 6, y: 17, 'text-anchor': 'end' }, plural(d.votes, 'vote')) : null,
        s('text', { class: 'muted', x: 6, y: 33 }, short(lines(d.lines) + ', ' + types(d), 28)),
      ]);
      const label = '#' + n.number + ': ' + d.title + '. ' + d.tier + ' risk, ' + plural(d.votes, 'vote') + ', ' + lines(d.lines);
      return clickable(g, label, () => select(n.number));
    }
    if (n.kind === 'issue') {
      const d = V.issues[n.number];
      add(g, [
        s('text', { class: 'strong', x: 14, y: 17 }, 'Issue #' + n.number),
        s('text', { class: 'votes', x: W - 14, y: 17, 'text-anchor': 'end' }, plural(d.votes, 'vote')),
        s('text', { class: 'muted', x: 14, y: 33 }, short(d.title, 26)),
      ]);
      const label = 'Issue #' + n.number + ': ' + d.title + '. ' + plural(d.votes, 'vote');
      return clickable(g, label, () => { location.hash = 'issue-' + n.number; });
    }
    g.append(s('text', { x: W / 2, y: H / 2 + 4, 'text-anchor': 'middle' }, short(n.fold.label, 28)));
    return clickable(g, n.fold.label + ': expand', () => { state.open.add(n.fold.id); render(); });
  }

  // 2. Overlap: a Venn diagram for two or three PRs, an UpSet past that.

  function overlapName(o) {
    if (o.id.startsWith('cluster-')) return 'Cluster ' + o.id.slice(8) + ': ' + numbered(o.members);
    const cluster = V.overlaps.find((c) => c.id.startsWith('cluster-') && o.members.every((m) => c.members.includes(m)));
    return and(o.members.map((n) => '#' + n)) + (cluster ? ', in cluster ' + cluster.id.slice(8) : '');
  }
  function regionName(o, r) {
    const ns = r.members.map((i) => '#' + o.members[i]);
    if (ns.length === 1) return 'Only ' + ns[0];
    if (ns.length === o.members.length && ns.length > 2) return 'All ' + ns.length;
    return and(ns);
  }
  function chooseRegion(key) {
    state.region = state.region === key ? null : key;
    render();
  }

  function overlapView() {
    const all = V.overlaps.filter((o) => o.members.some(inTopic));
    if (!all.length) return h('p', { class: 'note' }, state.topic ? 'No duplicates in this topic.' : 'No duplicate clusters.');
    const mine = state.pr ? all.filter((o) => o.members.includes(state.pr)) : [];
    const o = all.find((x) => x.id === state.overlap) || mine[0] || all[0];
    const option = (x) => h('option', { value: x.id, selected: x.id === o.id }, overlapName(x));
    const others = all.filter((x) => !mine.includes(x));
    const picker = h('select', { onchange: (e) => { state.overlap = e.target.value; state.region = null; render(); } },
      mine.length ? h('optgroup', { label: 'With #' + state.pr }, mine.map(option)) : null,
      h('optgroup', { label: mine.length ? 'Others' : 'Clusters and the duplicate pairs in them' }, others.map(option)));
    const members = o.members.map((n, i) => {
      const d = pr(n);
      return h('li', { class: o.circles.length ? 'set-key set-' + i : '' },
        h('button', { type: 'button', class: 'link', onclick: () => select(n) }, '#' + n), ' ',
        d ? d.title : '', h('small', { class: 'inline' }, ' ' + lines(o.lines[i]) + ' changed'));
    });
    const fixes = o.fixes.length
      ? h('p', { class: 'note' }, (o.members.length === 2 ? 'Both fix ' : 'All fix ') + numbered(o.fixes) + '.')
      : null;
    return [
      h('label', { class: 'pick' }, 'Show ', picker),
      h('ul', { class: 'members' }, members),
      fixes,
      h('div', { class: 'scrollbox', 'data-scroll': 'overlap' }, o.circles.length ? venn(o) : upset(o)),
      regionList(o),
    ];
  }

  function venn(o) {
    const c = o.circles;
    const maxX = Math.max(...c.map((q) => q.x + q.r));
    const maxY = Math.max(...c.map((q) => q.y + q.r));
    const M = 56;
    const k = Math.min(420 / maxX, 280 / maxY);
    const C = c.map((q) => ({ x: M + q.x * k, y: M / 2 + q.y * k, r: q.r * k }));
    const width = 2 * M + maxX * k, height = M + maxY * k;
    const svg = s('svg', {
      class: 'venn', width: width, height: height, viewBox: '0 0 ' + width + ' ' + height,
      role: 'img', 'aria-label': 'Venn diagram of ' + numbered(o.members) + '; the list below has every region',
    });
    C.forEach((q, i) => svg.append(s('circle', { class: 'set set-' + i, cx: q.x, cy: q.y, r: q.r })));
    // Each circle's name, outward from the middle of them all.
    const cx = C.reduce((a, q) => a + q.x, 0) / C.length, cy = C.reduce((a, q) => a + q.y, 0) / C.length;
    C.forEach((q, i) => {
      let dx = q.x - cx, dy = q.y - cy;
      const len = Math.hypot(dx, dy) || 1;
      [dx, dy] = len > 1 ? [dx / len, dy / len] : [0, -1];
      const anchor = dx > 0.3 ? 'start' : dx < -0.3 ? 'end' : 'middle';
      svg.append(s('text', {
        class: 'strong', x: q.x + dx * (q.r + 6), y: Math.max(12, Math.min(height - 4, q.y + dy * (q.r + 6) + 4)), 'text-anchor': anchor,
      }, '#' + o.members[i]));
    });
    // A label in each region, where it is widest.
    const keyAt = (x, y) => C.map((q, i) => ((x - q.x) ** 2 + (y - q.y) ** 2 <= q.r ** 2 ? i : -1)).filter((i) => i >= 0).join(',');
    const best = {};
    for (let gx = 0; gx <= 100; gx++) {
      for (let gy = 0; gy <= 70; gy++) {
        const x = M + (maxX * k * gx) / 100, y = M / 2 + (maxY * k * gy) / 70;
        const key = keyAt(x, y);
        if (!key) continue;
        const margin = Math.min(...C.map((q) => Math.abs(Math.hypot(x - q.x, y - q.y) - q.r)));
        if (!best[key] || margin > best[key].m) best[key] = { x: x, y: y, m: margin };
      }
    }
    for (const r of o.regions) {
      const key = r.members.join(',');
      const b = best[key];
      if (!b) continue;
      const label = regionName(o, r) + ': ' + plural(r.files.length, 'file');
      svg.append(clickable(s('text', {
        class: 'region' + (state.region === key ? ' chosen' : ''), x: b.x, y: b.y + 4, 'text-anchor': 'middle',
      }, plural(r.files.length, 'file')), label, () => chooseRegion(key)));
    }
    return svg;
  }

  function upset(o) {
    const regions = state.upset.has(o.id) ? o.regions : o.regions.slice(0, o.shown);
    const n = o.members.length;
    const LW = 150, CW = 32, RH = 24, TB = 110;
    const most = Math.max(...regions.map((r) => r.files.length));
    const files = o.members.map((_, i) => o.regions.filter((r) => r.members.includes(i)).reduce((a, r) => a + r.files.length, 0));
    const width = LW + regions.length * CW + 8, height = TB + n * RH + 8;
    const svg = s('svg', {
      class: 'upset', width: width, height: height, viewBox: '0 0 ' + width + ' ' + height,
      role: 'img', 'aria-label': 'UpSet plot of ' + numbered(o.members) + '; the list below has every intersection',
    });
    o.members.forEach((m, i) => {
      const y = TB + i * RH;
      if (i % 2 === 0) svg.append(s('rect', { class: 'row-bg', x: 0, y: y, width: width, height: RH }));
      svg.append(s('text', { x: LW - 10, y: y + RH / 2 + 4, 'text-anchor': 'end' },
        s('tspan', { class: 'strong' }, '#' + m), s('tspan', { class: 'muted' }, '  ' + plural(files[i], 'file'))));
    });
    regions.forEach((r, j) => {
      const x = LW + j * CW + CW / 2;
      const key = r.members.join(',');
      const bh = ((TB - 30) * r.files.length) / most;
      const column = s('g', {},
        s('rect', { class: 'hit', x: x - CW / 2, y: 0, width: CW, height: height }),
        s('rect', { class: 'bar' + (state.region === key ? ' chosen' : ''), x: x - 9, y: TB - 8 - bh, width: 18, height: bh }),
        s('text', { class: 'muted', x: x, y: TB - 12 - bh, 'text-anchor': 'middle' }, r.files.length));
      const on = r.members.map((i) => TB + i * RH + RH / 2);
      if (on.length > 1) column.append(s('line', { class: 'dot-line', x1: x, x2: x, y1: Math.min(...on), y2: Math.max(...on) }));
      for (let i = 0; i < n; i++) {
        column.append(s('circle', { class: 'dot' + (r.members.includes(i) ? ' on' : ''), cx: x, cy: TB + i * RH + RH / 2, r: 6 }));
      }
      svg.append(clickable(column, regionName(o, r) + ': ' + plural(r.files.length, 'file'), () => chooseRegion(key)));
    });
    const parts = [svg];
    if (o.folded && !state.upset.has(o.id)) {
      parts.push(h('p', {}, h('button', {
        type: 'button', class: 'fold', onclick: () => { state.upset.add(o.id); render(); },
      }, o.folded)));
    }
    return parts;
  }

  // Every region, as a list: the diagrams' equivalent.
  function regionList(o) {
    const all = o.circles.length || state.upset.has(o.id) ? o.regions : o.regions.slice(0, o.shown);
    return h('ul', { class: 'regions' }, all.map((r) => {
      const key = r.members.join(',');
      const chosen = state.region === key;
      const word = r.members.length > 1 ? ' in common' : '';
      const item = h('li', { class: chosen ? 'chosen' : '' }, h('button', {
        type: 'button', class: 'link', 'aria-expanded': String(chosen), onclick: () => chooseRegion(key),
      }, regionName(o, r) + ': ' + plural(r.files.length, 'file') + ', ' + lines(r.lines) + word));
      if (chosen) {
        item.append(h('ul', {}, r.files.map((f) => h('li', {},
          h('code', {}, f.path), ' ',
          h('small', { class: 'inline' }, r.members.map((m, i) => '#' + o.members[m] + ' ' + f.lines[i]).join(', ') + ' lines')))));
        item.append(h('p', { class: 'note' }, 'Diffs: ', r.members.map((m, i) => [
          i ? ', ' : '', h('a', { href: pr(o.members[m]).url + '/files' }, '#' + o.members[m]),
        ])));
      }
      return item;
    }));
  }

  // 3. The dependency tree: every PR once, by lane in review order.

  function findPath(node, n) {
    for (let i = 0; i < node.children.length; i++) {
      const child = node.children[i];
      if (child.number === n) return [i];
      const path = findPath(child, n);
      if (path) return [i].concat(path);
    }
    return null;
  }
  function revealTree(n) {
    for (const root of T()) {
      const path = findPath(root, n);
      if (!path) continue;
      let node = root, key = 'lane-' + root.lane;
      for (const i of path) {
        if (i >= node.shown) state.tree.add(key);
        node = node.children[i];
        key = 'pr-' + node.number;
      }
      return;
    }
  }

  function treeView() {
    const box = h('div', { class: 'scrollbox tree-box', 'data-scroll': 'tree' });
    for (const root of T()) {
      const all = V.lanes[root.lane];
      box.append(h('h3', {}, capital(root.lane) + ' lane: ' + (state.topic ? L()[root.lane] + ' of ' + all : all)));
      box.append(h('ul', { class: 'tree', role: 'tree', 'aria-label': root.lane + ' lane' }, treeChildren(root, 'lane-' + root.lane)));
    }
    return [h('p', { class: 'note' }, 'Folds say what they hold; click one to expand it.'), box];
  }
  function treeChildren(node, key) {
    const open = state.tree.has(key);
    const kids = open ? node.children : node.children.slice(0, node.shown);
    const items = kids.map(treeRow);
    if (!open && node.folded) {
      items.push(h('li', { role: 'none' }, h('button', {
        type: 'button', class: 'fold', onclick: () => { state.tree.add(key); render(); },
      }, node.folded)));
    }
    return items;
  }
  function treeRow(node) {
    const n = node.number, d = pr(n);
    const meta = [d.lane + ' ' + d.rank];
    if (d.votes) meta.push(plural(d.votes, 'vote'));
    if (node.also_on.length) meta.push('also on ' + numbered(node.also_on));
    if (d.draft) meta.push('draft');
    for (const reason of d.waiting || []) if (reason !== 'draft') meta.push(reason);
    const li = h('li', { role: 'treeitem', 'aria-selected': String(n === state.pr) },
      h('button', { type: 'button', class: 'row' + (n === state.pr ? ' selected' : ''), onclick: () => select(n) },
        badge(d.tier), h('span', { class: 'strong' }, '#' + n), h('span', { class: 'title' }, d.title),
        d.fixes.map((i) => h('span', { class: 'tag' }, 'fixes #' + i)),
        h('span', { class: 'meta' }, meta.join(', '))));
    if (node.children.length) li.append(h('ul', { role: 'group' }, treeChildren(node, 'pr-' + n)));
    return li;
  }

  // 4. The reach map: the code as crate, directory and end point, with a
  // PR's end points marked and the rest folded.

  function leaves(node) {
    return node.path ? [node] : node.children.flatMap(leaves);
  }
  function kindOf(list) {
    const kinds = new Set(list.map((l) => l.kind));
    return kinds.size === 1 ? [...kinds][0] : 'end points';
  }
  // The base tree's end points, and those the PR touches that it lacks,
  // placed in Rust.
  function codeTree(d) {
    const roots = JSON.parse(JSON.stringify(V.code));
    for (const { top, dir, leaf } of d ? d.unlisted : []) {
      let crate = roots.find((r) => !r.path && r.name === top);
      if (!crate) roots.push(crate = { name: top, path: null, kind: null, children: [] });
      let parent = crate;
      if (dir) {
        parent = crate.children.find((c) => !c.path && c.name === dir);
        if (!parent) crate.children.push(parent = { name: dir, path: null, kind: null, children: [] });
      }
      if (!parent.children.some((c) => c.path === leaf.path)) parent.children.push(leaf);
    }
    return roots;
  }

  function reachView() {
    const d = state.pr ? pr(state.pr) : null;
    const added = new Map(), edited = new Map(), reached = new Map();
    if (d) {
      for (const kind in d.reach) {
        for (const p of d.reach[kind].added) added.set(p, kind);
        for (const p of d.reach[kind].edited) edited.set(p, kind);
      }
      // Each with its way: from the item the PR edits to the one in it.
      for (const [e, way] of d.radius || []) reached.set(V.endpoints[e], way.map((i) => V.items[i]));
    }
    const mark = (path) => (added.has(path) ? '+' : edited.has(path) ? '~' : reached.has(path) ? '>' : '');
    // Lean's items are modules, each imported by the next.
    const lean = V.language === 'lean';
    const through = lean ? 'through imports' : 'through code';
    const parts = [];
    if (!d) {
      parts.push(h('p', { class: 'note' }, 'Choose a pull request in any tab, or find one above, to mark the end points it adds (+) and edits (~), and those it reaches ' + through + ' (>).'));
    } else {
      let text = '#' + state.pr + ' adds ' + plural(added.size, 'end point') + ', edits ' + edited.size +
        ', and reaches ' + reached.size + ' ' + through;
      if (d.downstream) text += '; ' + plural(d.downstream, 'module') + (d.downstream === 1 ? ' imports' : ' import') + ' what it edits, directly or not';
      if (d.shared) text += '; it changes ' + plural(d.shared, 'shared file') + ' in no end point';
      parts.push(h('p', { class: 'note' }, text + '. Untouched parts of the code are folded.'));
    }
    // `Attention::forward uses Tensor::matmul, which uses Shape::elem_count`,
    // with each item's file in its title; Lean's import.
    const verb = lean ? 'imports' : 'uses';
    const used = (items) => {
      const out = [];
      items.slice().reverse().forEach(([file, item], i) => {
        if (i) out.push(i === 1 ? ' ' + verb + ' ' : ', which ' + verb + ' ');
        out.push(h('code', { title: file }, item));
      });
      return out;
    };
    const untouched = d ? 'untouched ' : '';
    function draw(node, key) {
      if (node.path) {
        const m = mark(node.path);
        const how = m === '+' ? ', added' : m === '~' ? ', edited' : m === '>' ? ', reached: ' : '';
        const by = m === '>' ? used(reached.get(node.path)) : [];
        return h('li', { class: m ? 'marked' : '' }, h('span', { class: 'mark' }, m), ' ', node.name,
          h('small', { class: 'inline' }, ' ' + node.kind + how, ...by));
      }
      const all = leaves(node);
      const marked = all.filter((l) => mark(l.path));
      const open = state.code.has(key);
      const expand = () => { state.code.add(key); render(); };
      if (!marked.length && !open) {
        return h('li', {}, h('span', { class: 'dir' }, node.name), ' ',
          h('button', { type: 'button', class: 'fold', onclick: expand }, '... ' + all.length + ' ' + untouched + kindOf(all)));
      }
      const kids = [];
      const rest = [];
      for (const child of node.children) {
        if (child.path && !open && !mark(child.path)) rest.push(child);
        else kids.push(draw(child, key + '/' + child.name));
      }
      if (rest.length) {
        kids.push(h('li', {}, h('button', { type: 'button', class: 'fold', onclick: expand }, '... ' + rest.length + ' ' + untouched + kindOf(rest))));
      }
      return h('li', {}, h('span', { class: 'dir' }, node.name),
        h('small', { class: 'inline' }, ' ' + kindOf(all) + ' ' + marked.length + '/' + all.length), h('ul', {}, kids));
    }
    const tree = codeTree(d);
    parts.push(h('div', { class: 'scrollbox', 'data-scroll': 'reach' },
      h('ul', { class: 'tree code' }, tree.map((c) => draw(c, c.name)))));
    if (state.code.size) {
      parts.push(h('p', {}, h('button', { type: 'button', class: 'link', onclick: () => { state.code.clear(); render(); } }, 'Fold all')));
    }
    return parts;
  }

  // 5. Merge together: of a lane's first few PRs, or a topic's, the set
  // to merge, in order, on the left, and the rest on the right, each sized
  // by its score, with how they relate between them. The plan's lists are
  // in the page; this shows the one drawn.

  const ROW = 40, DOT = 16, COLUMN = 320, MIDDLE = 240;

  function why(w) {
    switch (w.kind) {
      case 'draft': return 'a draft';
      case 'waiting': return 'waiting (' + w.reasons.join(', ') + ')';
      case 'other-branch': return 'lands on ' + w.branch;
      case 'conflicts-with-rev': return 'conflicts with the revision';
      case 'same-work': return 'the same work as #' + w.with;
      case 'conflicts': return 'conflicts with #' + w.with;
      case 'stacked-on': return 'stacked on #' + w.base + ', not merged';
      case 'together': return 'conflicts once merged together';
      default: return 'head not fetched';
    }
  }

  function togetherView() {
    const lanes = LANES.filter((l) => V.together.some((p) => p.scope === l + ' lane'));
    const parts = [];
    let plan = null;
    if (state.topic) {
      plan = V.together.find((p) => p.scope === 'topic ' + state.topic);
      parts.push(h('p', { class: 'note' },
        plan ? 'The first ' + plural(plan.considered.length, 'PR') + ' of topic ' + state.topic + ', in review order. '
          : 'Topic ' + state.topic + ' has fewer than two PRs to plan. ',
        h('button', { type: 'button', class: 'link', onclick: () => setTopic(null) }, 'Plan each lane instead')));
    } else {
      let lane = state.lane;
      if (!lanes.includes(lane)) lane = lanes[0];
      plan = V.together.find((p) => p.scope === lane + ' lane');
      parts.push(h('div', { class: 'lane-picker', role: 'tablist', 'aria-label': 'Lanes' },
        lanes.map((l) => h('button', {
          type: 'button', role: 'tab', 'aria-selected': String(l === lane),
          onclick: () => { state.lane = l; writeHash(); render(); },
        }, capital(l)))));
    }
    for (const div of document.querySelectorAll('#plans > .plan')) div.hidden = !plan || div.dataset.plan !== plan.scope;
    if (!plan) return parts;
    if (!plan.considered.length) {
      parts.push(h('p', { class: 'note' }, 'No PRs to plan.'));
      return parts;
    }
    const out = plan.left_out.map((l) => l.number);
    const rows = Math.max(plan.merge.length, out.length, 1);
    const left = COLUMN, right = COLUMN + MIDDLE;
    const width = right + COLUMN, height = 34 + rows * ROW;
    const top = Math.max(0, ...plan.considered.map((n) => pr(n) ? pr(n).score : 0)) || 1;
    const radius = (n) => 4 + (DOT - 4) * Math.sqrt(Math.max(pr(n) ? pr(n).score : 0, 0) / top);
    const at = {};
    plan.merge.forEach((n, i) => { at[n] = { x: left, y: 40 + i * ROW, side: 'merge' }; });
    out.forEach((n, i) => { at[n] = { x: right, y: 40 + i * ROW, side: 'out' }; });
    const chosen = state.pr && at[state.pr] ? state.pr : null;
    const svg = s('svg', {
      class: 'together', width: width, height: height, viewBox: '0 0 ' + width + ' ' + height,
      role: 'group', 'aria-label': 'Which PRs to merge together',
    }, s('defs', {}, s('marker', {
      id: 'stack-arrow', viewBox: '0 0 10 10', refX: 10, refY: 5, markerWidth: 7, markerHeight: 7,
      orient: 'auto-start-reverse',
    }, s('path', { d: 'M0,0 L10,5 L0,10 z', class: 'stack-head' }))),
      s('text', { class: 'strong', x: left - DOT - 8, y: 16, 'text-anchor': 'end' }, 'Merge, in this order: ' + plan.merge.length),
      s('text', { class: 'strong', x: right + DOT + 8, y: 16 }, 'Left out: ' + out.length));
    // Edges first, under the nodes. A stack's arrow runs from the base to
    // the PR stacked on it; edges in a column bow into the middle, and a
    // pair's edges are spread apart. PRs that change the same items merge
    // cleanly, and there can be many: they are drawn for the chosen PR.
    let unshown = 0;
    // A pair's key, either way round: a stack's edge runs from the PR
    // stacked to its base, the rest from the lower number.
    const pair = (e) => Math.min(e.from, e.to) + '-' + Math.max(e.from, e.to);
    const pairs = {};
    for (const e of plan.edges) (pairs[pair(e)] = pairs[pair(e)] || []).push(e);
    for (const e of plan.edges) {
      if (e.kind === 'change-same-items' && e.from !== chosen && e.to !== chosen) {
        unshown++;
        continue;
      }
      const all = pairs[pair(e)];
      const spread = (all.indexOf(e) - (all.length - 1) / 2) * 12;
      const [from, to] = e.kind === 'stacked-on' ? [at[e.to], at[e.from]] : [at[e.from], at[e.to]];
      if (!from || !to) continue;
      const rf = radius(e.kind === 'stacked-on' ? e.to : e.from), rt = radius(e.kind === 'stacked-on' ? e.from : e.to);
      let d;
      if (from.side !== to.side) {
        const x1 = from.x + (from.side === 'merge' ? rf : -rf), x2 = to.x + (to.side === 'merge' ? rt : -rt);
        const mid = (x1 + x2) / 2;
        d = 'M' + x1 + ',' + from.y + ' C' + mid + ',' + (from.y + spread) + ' ' + mid + ',' + (to.y + spread) + ' ' + x2 + ',' + to.y;
      } else {
        const sign = from.side === 'merge' ? 1 : -1;
        const bow = sign * (Math.min(MIDDLE / 2 - 20, 24 + Math.abs(to.y - from.y) / 3) + spread);
        const x1 = from.x + sign * rf, x2 = to.x + sign * rt;
        d = 'M' + x1 + ',' + from.y + ' C' + (x1 + bow) + ',' + from.y + ' ' + (x2 + bow) + ',' + to.y + ' ' + x2 + ',' + to.y;
      }
      const faint = chosen && e.from !== chosen && e.to !== chosen;
      svg.append(s('path', {
        class: 'tedge ' + e.kind + (faint ? ' faint' : ''), d: d,
        'marker-end': e.kind === 'stacked-on' ? 'url(#stack-arrow)' : null,
      }, s('title', {}, '#' + e.from + ' ' + e.kind.replace(/-/g, ' ') + ' #' + e.to)));
    }
    const reasons = Object.fromEntries(plan.left_out.map((l) => [l.number, why(l.why)]));
    for (const n of plan.considered) {
      const p = at[n], d = pr(n);
      if (!p || !d) continue;
      const merge = p.side === 'merge';
      const x = merge ? -DOT - 8 : DOT + 8, anchor = merge ? 'end' : 'start';
      const place = merge ? (plan.merge.indexOf(n) + 1) + '. ' : '';
      const g = s('g', { class: 'tnode ' + p.side + (n === state.pr ? ' selected' : ''), transform: 'translate(' + p.x + ',' + p.y + ')' },
        s('circle', { class: 'dot', r: radius(n) }),
        s('text', { class: 'strong', x: x, y: -2, 'text-anchor': anchor }, place + '#' + n + ' ' + short(d.title, 38)),
        s('text', { class: 'muted', x: x, y: 13, 'text-anchor': anchor },
          merge ? d.lane + ' #' + d.rank + ', score ' + d.score.toFixed(1) : reasons[n]));
      const label = place + '#' + n + ': ' + d.title + '. Score ' + d.score + (merge ? '' : '; left out: ' + reasons[n]);
      svg.append(clickable(g, label, () => select(n)));
    }
    parts.push(h('div', { class: 'scrollbox', 'data-scroll': 'together' }, svg));
    const sample = (kind) => s('svg', { class: 'sample', width: 28, height: 10, 'aria-hidden': 'true' },
      s('path', { class: 'tedge ' + kind, d: 'M1,5 L27,5' }));
    parts.push(h('p', { class: 'note legend' }, 'A node is as large as its score. ',
      sample('conflicts'), ' conflict, ', sample('duplicates'), ' the same work, ',
      sample('change-same-items'), ' change the same items',
      unshown ? ' (' + plural(unshown, 'pair') + ', drawn for the PR chosen)' : '', ', ',
      sample('stacked-on'), ' stacked on. ',
      plan.rebase.length ? plural(plan.rebase.length, 'other open PR') + ' then need a rebase, listed below.' : 'No other open PR then needs a rebase.'));
    return parts;
  }

  window.addEventListener('hashchange', readHash);
  let resized = null;
  window.addEventListener('resize', () => {
    clearTimeout(resized);
    resized = setTimeout(() => { if (state.tab === 'graph') render(); }, 150);
  });
  readHash();
})();
