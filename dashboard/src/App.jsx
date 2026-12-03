import React, { useEffect, useMemo, useRef, useState } from 'react';
import { get, ago, hm, STALE_SECS, parseParams, setParams } from './api.js';

const REFRESH_MS = 30000;

function Bar({ label, value }) {
  const pct = Math.max(0, Math.min(100, Number(value) || 0));
  const cls = pct >= 95 ? 'bad' : pct >= 80 ? 'warn' : 'ok';
  return (
    <>
      <div className="barlbl"><span>{label}</span><span>{pct.toFixed(0)}%</span></div>
      <div className="bar"><i className={cls} style={{ width: `${pct}%` }} /></div>
    </>
  );
}

function usePoll(load, interval = REFRESH_MS) {
  const [data, setData] = useState(null);
  const [error, setError] = useState('');
  useEffect(() => {
    let alive = true;
    const tick = async () => {
      try {
        const v = await load();
        if (alive) { setData(v); setError(''); }
      } catch (e) {
        if (alive) setError(String(e.message || e));
      }
    };
    tick();
    const id = setInterval(tick, interval);
    return () => { alive = false; clearInterval(id); };
  }, [interval]);
  return { data, error };
}

function ViaBadge({ via }) {
  if (!via) return null;
  return <span className={`badge via ${via}`} title="how this host is reached — same decision as fleetd iroh status">via {via}</span>;
}

function MachineGrid({ loads, machines, resources, routes, onPick }) {
  const gates = useMemo(() => {
    const m = {};
    (loads?.hosts || []).forEach((h) => { m[h.host] = h; });
    return m;
  }, [loads]);
  const names = useMemo(() => {
    const s = new Set();
    (resources?.hosts || []).forEach((h) => s.add(h.host));
    Object.keys(gates).forEach((h) => s.add(h));
    (machines || []).forEach((m) => s.add(m.id.replace(/^ssh:/, '')));
    return [...s].sort();
  }, [resources, gates, machines]);
  if (!names.length) return <div className="panel">no machines reported yet</div>;
  return (
    <div className="grid">
      {names.map((name) => {
        const g = gates[name] || {};
        const r = (resources?.hosts || []).find((h) => h.host === name) || {};
        const m = (machines || []).find((x) => x.id === name || x.channel === `ssh:${name}`);
        const stale = (g.age_secs ?? STALE_SECS + 1) > STALE_SECS;
        return (
          <div className={`card${stale ? ' stale' : ''}`} key={name} onClick={() => onPick(name)}>
            <h3>
              <span className={`dot${(r.tools ?? 0) > 0 || r.vm ? ' on' : ''}`} />
              <span>{name}</span>
              <span className={`badge ${g.gate || 'unknown'}`}>{g.gate || 'no sample'}</span>
              <ViaBadge via={routes?.hosts?.[name]} />
            </h3>
            <Bar label="CPU" value={g.cpu_pct ?? 0} />
            <Bar label="MEM" value={g.mem_pct ?? 0} />
            <Bar label="DISK" value={g.disk_pct ?? 0} />
            <div className="barlbl">
              <span>{r.tools ?? 0} tools{m ? ` · ${m.running}/${m.slots} jobs` : ''}</span>
              <span>{g.age_secs !== undefined ? `sampled ${ago(g.sampled_at || Date.now() / 1000 - g.age_secs)} ago` : 'no sample'}</span>
            </div>
            {stale && <div style={{ color: 'var(--dim)', fontSize: 11 }}>data stale (&gt;600s)</div>}
          </div>
        );
      })}
    </div>
  );
}

function TaskTable({ rows }) {
  return (
    <table>
      <thead><tr><th>id</th><th>repo</th><th>source</th><th>status</th><th>seat</th><th>age</th><th>evidence</th></tr></thead>
      <tbody>
        {(rows || []).map((r) => (
          <tr key={r.id}>
            <td title={r.id}>{r.id.slice(0, 18)}</td>
            <td>{r.repo || '-'}</td>
            <td>{r.source || 'user'}</td>
            <td><span className={`chip ${r.status}`}>{r.status}</span></td>
            <td>{r.claimed_by || '-'}</td>
            <td>{ago(r.created_at)}</td>
            <td>{r.evidence_path ? <a href={r.evidence_path}>link</a> : '-'}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function TasksView({ onWatch }) {
  const { data: queue } = usePoll(() => get('/v1/queue'));
  const { data: summary } = usePoll(() => get('/v1/fleet/summary'));
  const { data: loads } = usePoll(() => get('/v1/load'));
  const { data: machines } = usePoll(() => get('/v1/machines'));
  const { data: resources } = usePoll(() => get('/v1/resources'));
  const { data: routes } = usePoll(() => get('/v1/routes'));
  const [repo, setRepo] = useState('');
  const [status, setStatus] = useState('');
  const [source, setSource] = useState('');
  const rows = (queue?.active || []).filter((r) =>
    (!repo || r.repo === repo) && (!status || r.status === status) && (!source || r.source === source)
  );
  const repos = [...new Set((queue?.active || []).map((r) => r.repo).filter(Boolean))].sort();
  return (
    <>
      <section className="panel">
        <h2>Machine resources</h2>
        <MachineGrid loads={loads} machines={machines} resources={resources} routes={routes} onPick={(h) => setParams('host', h)} />
      </section>
      <section className="panel">
        <h2>Task pipeline {queue?.counts ? JSON.stringify(queue.counts) : ''}</h2>
        <div className="filters">
          <select value={repo} onChange={(e) => setRepo(e.target.value)}>
            <option value="">all repos</option>
            {repos.map((r) => <option key={r} value={r}>{r}</option>)}
          </select>
          <select value={status} onChange={(e) => setStatus(e.target.value)}>
            {['', 'queued', 'claimed', 'delivered', 'review'].map((s) => <option key={s} value={s}>{s || 'all statuses'}</option>)}
          </select>
          <select value={source} onChange={(e) => setSource(e.target.value)}>
            {['', 'user', 'todo', 'ci', 'security'].map((s) => <option key={s} value={s}>{s || 'all sources'}</option>)}
          </select>
        </div>
        <TaskTable rows={rows} />
      </section>
      <section className="panel">
        <h2>Seats · {summary?.seats?.length ?? 0}</h2>
        <div className="grid">
          {(summary?.seats || []).map((s) => (
            <div className="card" key={s.seat} onClick={() => onWatch?.(s.seat)} style={{ cursor: 'pointer' }} title="watch the seat stream">
              <h3>{s.seat}<span className={`badge ${s.status}`}>{s.status}</span></h3>
              <div className="barlbl"><span>{s.current_tag || 'idle'}</span><span>{ago(s.updated_at)}</span></div>
            </div>
          ))}
        </div>
      </section>
    </>
  );
}

function HostView({ host, onBack }) {
  const { data, error } = usePoll(() => get(`/v1/host/${encodeURIComponent(host)}`));
  return (
    <>
      <button className="back" onClick={onBack}>← all hosts</button>
      <section className="panel">
        <h2>{host} {data?.load ? <span className={`badge ${data.load.gate}`}>{data.load.gate}</span> : null} <ViaBadge via={data?.via} /></h2>
        {error && <div style={{ color: 'var(--bad)' }}>{error}</div>}
        <Bar label="CPU" value={data?.load?.cpu_pct ?? 0} />
        <Bar label="MEM" value={data?.load?.mem_pct ?? 0} />
        <Bar label="DISK" value={data?.load?.disk_pct ?? 0} />
        <p className="barlbl">
          <span>{(data?.load?.age_secs ?? 0) > STALE_SECS ? 'stale sample' : 'fresh sample'}</span>
          <span>{data?.load ? `sampled ${ago(data.load.sampled_at)} ago` : 'no sample'}</span>
        </p>
        <div className="kv">
          <b>os / slots</b><span>{data?.machine?.os || '-'} / {data?.machine?.slots ?? 0} ({data?.machine?.running ?? 0} running)</span>
          <b>capabilities</b><span>{(data?.caps || []).join(', ') || '-'}</span>
          <b>tools</b><span>{(data?.tools || []).slice(0, 20).join(', ') || '-'}</span>
          <b>devices</b><span>{(data?.devices || []).map((d) => `${d.name}:${d.state}`).join(', ') || '-'}</span>
        </div>
      </section>
      <section className="panel">
        <h2>Seats on {host}</h2>
        <table>
          <thead><tr><th>seat</th><th>state</th><th>open</th><th>blocked</th><th>last seen</th></tr></thead>
          <tbody>
            {(data?.seats || []).map((s) => (
              <tr key={s.seat}><td>{s.seat}</td><td>{s.state}</td><td>{s.open}</td><td>{s.blocked}</td><td>{ago(s.last_event_ts)}</td></tr>
            ))}
          </tbody>
        </table>
      </section>
      <section className="panel">
        <h2>In-flight tasks</h2>
        <TaskTable rows={data?.tasks} />
      </section>
    </>
  );
}

function HostOverview({ onPick }) {
  const { data: loads } = usePoll(() => get('/v1/load'));
  const { data: machines } = usePoll(() => get('/v1/machines'));
  const { data: resources } = usePoll(() => get('/v1/resources'));
  const { data: routes } = usePoll(() => get('/v1/routes'));
  return <MachineGrid loads={loads} machines={machines} resources={resources} routes={routes} onPick={onPick} />;
}

// Health page (TRAY-HEALTH-001): the /v1/health face read-only. Worst seats
// first is the API's own sort; the banner lifts dead/stuck seats, stuck
// reviews and red gates to the top of the page. Seat words are the
// HEALTH-VOCAB-001 lexicon: idle/busy/stuck/dead.
function HealthBanner({ alerts, seats }) {
  const gateRed = (seats || []).filter((s) => s.load_gate === 'paused' || s.load_gate === 'frozen');
  const rows = [
    ...(alerts || []).map((a) => ({ key: `${a.kind}:${a.seat}`, text: a.message, sev: a.kind === 'seat.idle.blocked' ? 'warn' : 'bad' })),
    ...gateRed.map((s) => ({ key: `gate:${s.seat}`, text: `seat ${s.seat} gate red: ${s.load_gate}`, sev: 'bad' })),
  ];
  if (!rows.length) return null;
  return (
    <section className="banners">
      {rows.map((r) => <div key={r.key} className={`banner ${r.sev}`}>{r.text}</div>)}
    </section>
  );
}

function HealthGrid({ seats, selfHost, onWatch }) {
  if (!seats?.length) return <div style={{ color: 'var(--dim)' }}>no seats known yet</div>;
  return (
    <div className="grid">
      {seats.map((s) => (
        <div className={`card lv-${s.level}`} key={s.seat} onClick={() => onWatch?.(s.seat)} style={{ cursor: 'pointer' }} title="watch the seat stream">
          <h3>
            <span className={`badge lv ${s.level}`}>{s.level}</span>
            <span>{s.seat}</span>
            <span className="badge via" title="machine this seat runs on">
              {s.host === '-' ? 'unplaced' : s.host === selfHost ? 'this host' : s.host}
            </span>
          </h3>
          {s.task && (
            <>
              <div className="barlbl"><span>{s.task.repo || s.task.id}</span><span>{s.task.progress}%</span></div>
              <div className="bar"><i className={s.task.progress >= 95 ? 'ok' : 'warn'} style={{ width: `${s.task.progress}%` }} /></div>
            </>
          )}
          <div className="barlbl">
            <span>{s.inflight} in flight{s.stuck_review ? ` · ${s.stuck_review} stuck review` : ''}</span>
            <span>{s.idle_min != null ? `idle ${s.idle_min}m` : (s.state || '-')}</span>
          </div>
          {s.reasons?.length > 0 && <div className="why">{s.reasons.join('; ')}</div>}
        </div>
      ))}
    </div>
  );
}

function HealthView({ onWatch }) {
  const { data, error } = usePoll(() => get('/v1/health'));
  return (
    <>
      <HealthBanner alerts={data?.alerts} seats={data?.seats} />
      {error && <div style={{ color: 'var(--bad)' }}>{error}</div>}
      <section className="panel">
        <h2>Seats · {(data?.seats || []).length} · on {data?.self_host || '-'}</h2>
        <HealthGrid seats={data?.seats} selfHost={data?.self_host} onWatch={onWatch} />
      </section>
    </>
  );
}

// Seat stream view (SEAT-CHANNEL-STREAM slice 3): the board's attach face.
// One SSE connection per seat — the server replays the transcript tail and
// then pushes every new line as it lands; reconnects are EventSource's own
// job. Read-only on purpose: the intervention face stays `fleetd seat send`
// (and `seat fire`), the board only watches.
function SeatStreamView({ seat, onBack }) {
  const [lines, setLines] = useState([]);
  const [live, setLive] = useState(false);
  const boxRef = useRef(null);
  const { data: summary } = usePoll(() => get('/v1/fleet/summary'));
  const me = (summary?.seats || []).find((s) => s.seat === seat);
  useEffect(() => {
    setLines([]);
    setLive(false);
    const es = new EventSource(`/v1/seats/${encodeURIComponent(seat)}/stream`);
    es.onopen = () => setLive(true);
    es.onmessage = (e) => setLines((prev) => [...prev.slice(-800), e.data]);
    return () => es.close();
  }, [seat]);
  useEffect(() => {
    const box = boxRef.current;
    if (box) box.scrollTop = box.scrollHeight;
  }, [lines]);
  return (
    <>
      <button className="back" onClick={onBack}>← all tasks</button>
      <section className="panel">
        <h2>
          seat {seat}
          {me && <span className={`badge ${me.status}`}>{me.status}</span>}
          <span className={`badge via ${live ? 'ok' : ''}`}>{live ? 'live' : 'connecting…'}</span>
        </h2>
        <pre className="stream" ref={boxRef}>{lines.join('\n')}</pre>
        <p className="barlbl">
          <span>sse /v1/seats/{seat}/stream · tail 200 then follow</span>
          <span>intervene from the cli: fleetd seat send {seat} "..."</span>
        </p>
      </section>
    </>
  );
}

export default function App() {
  const initial = useMemo(() => parseParams(window.location.search), []);
  const [view, setView] = useState(initial.view === 'host' ? 'host' : initial.view === 'health' ? 'health' : initial.view === 'seat' && initial.seat ? 'seat' : 'tasks');
  const [host, setHost] = useState(initial.host);
  const [seat, setSeat] = useState(initial.seat);
  // Phone landing: single-column host mode by default (design DASH-3a §3).
  useEffect(() => {
    if (!initial.view && window.innerWidth <= 480) setView('host');
  }, []);

  const switchView = (v) => {
    setView(v);
    setParams(v, v === 'host' ? host : '', v === 'seat' ? seat : '');
  };
  const pick = (h) => {
    setHost(h);
    setView('host');
    setParams('host', h);
  };
  const watch = (s) => {
    setSeat(s);
    setView('seat');
    setParams('seat', '', s);
  };
  return (
    <>
      <header>
        <h1>fleetd board</h1>
        <div className="tabs">
          <button className={view === 'tasks' ? 'on' : ''} onClick={() => switchView('tasks')}>tasks</button>
          <button className={view === 'health' ? 'on' : ''} onClick={() => switchView('health')}>health</button>
          <button className={view === 'host' ? 'on' : ''} onClick={() => switchView('host')}>machines</button>
        </div>
        <div className="meta">auto-refresh 30s · {hm(Date.now() / 1000)}</div>
      </header>
      <main>
        {view === 'tasks' ? <TasksView onWatch={watch} /> : view === 'health' ? <HealthView onWatch={watch} /> : view === 'seat' && seat ? <SeatStreamView seat={seat} onBack={() => switchView('tasks')} /> : host ? <HostView host={host} onBack={() => switchView('tasks')} /> : <HostOverview onPick={pick} />}
      </main>
    </>
  );
}
