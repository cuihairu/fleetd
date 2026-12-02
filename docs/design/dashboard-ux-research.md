# fleetd dashboard UX research report

**Recommendation: B — Attention-first.** Put current exceptions at the top, then give the operator a compact view of machine workload and recent activity. Use the same landing page on desktop and phone.

This report is based on the React source, the server’s read endpoint handlers, and published accessibility guidance. The sandbox blocked access to the local dashboard, so the viewport layouts are design targets. No report path appeared in the request, and the workspace is read-only, so the Markdown report is provided here.

## 1. Information architecture

| Rank | Operator question | What the overview should answer |
|---|---|---|
| 1 | Is the fleet alive, and is anything stuck right now? | Did the controller respond? Which hosts, seats, or tasks need investigation? Which signals are unavailable? |
| 2 | What is each machine or seat doing, and is it progressing? | Where is work assigned? When did the seat last report activity? When did the task last show evidence of progress? |
| 3 | What happened in the last few hours? | What was dispatched, what failed, and what happened at review? Link each entry to the relevant entity when the association is known. |

### Default overview

| Region | Contents |
|---|---|
| **Header** | Overview, Machines, and Activity links. Controller response status, last successful core refresh, and labeled **Refresh now** and **Pause updates** controls. |
| **Needs attention** | Current confirmed stalls, blocked seats, escalated reviews, and actionable loss of visibility. Up to three rows show severity, affected entity, reason, and age. A count and **View all** expose overflow. |
| **Current work** | Queue counts with distinct labels for queued, claimed, delivered, and awaiting review. Below them, a compact machine table shows reachability, running/available slots, seat activity, and resource sample age. Machine rows lead to seats and assigned work. |
| **Recent activity** | A newest-first ledger with event time, outcome, and subject. The overview previews the last 4 hours, with a link to the full Activity view. |

**1440 × 900 desktop.** Above the fold, show the header and refresh controls, the entire attention strip including its overflow count, queue counts, filter controls, and both preview tables. Budget for eight machine rows and six activity rows, with **All machines** and **Full activity** visible. Use roughly 60% of the lower region for Current work and 40% for Recent activity.

**390 × 844 phone.** Above the fold, show controller response and update age, up to two exception rows with their overflow count, the queue counts, the first two machine rows, and labeled links to Machines and Activity. Stack Current work above the activity preview. Give machine rows two lines for host/state and workload/sample age. Keep CPU, memory, disk, and detailed history one tap away. Under text enlargement, let content flow vertically.

### Drill-downs

Use addressable views for **Overview → Machine → Seat → Task**. Preserve existing `?view=host&host=…` links. Machine detail shows capacity, resource samples, and associated seats. Seat detail shows current assignment, last activity, explicit progress evidence when available, and recent outcomes. Task detail shows status, age, assignment, recorded milestones, and evidence with descriptive labels. Attention and Activity rows can link directly to the relevant detail. Browser Back restores filters, scroll position, and the originating link.

Host-to-seat and seat-to-task associations need verified identifiers. The checked-in host endpoint uses partial matching rules, and the fleet summary’s seat rows lack a host field. Where the association is uncertain, show **Host unconfirmed** or **Task link unavailable** and keep the seat or task discoverable in its flat list. [Host endpoint](/home/cui/workspaces/fleetd/crates/scheduler/src/events.rs:943) · [Fleet summary](/home/cui/workspaces/fleetd/crates/report/src/summary.rs:19)

## 2. Component inventory

| Region | Minimum components | Empty, stale, and error behavior |
|---|---|---|
| **Header** | Text status, absolute last-success time, refresh and pause buttons | Start at **Checking controller**. On failure, show **Controller check failed** and retain the last successful time. If core requests disagree, show **Partial data** and identify the affected sources. |
| **Needs attention** | Severity chip plus reason, entity link, age, overflow link | Show **No current exceptions** once required sources are fresh. If coverage is incomplete, show **Attention status incomplete** with the affected source. Mark cached exceptions **Last known**. |
| **Current work** | Labeled count links, compact machine table, seat and task tables in detail, numeric resource values and sample age | Distinguish **No machines reported**, **No matches**, and **Machine data unavailable**. Keep last good rows on a failed request and show a scoped **Retry**. Label old values **Stale · sampled 14m ago**. Show **No sample** for missing values. Reserve `0%` for a measured zero. |
| **Recent activity** | Timestamped rows, event label, linked subject, time window, coverage notice | Distinguish **No recorded events in this window** from **History incomplete** and **Activity unavailable**. Keep available rows visible if one history source fails. |
| **Detail views** | Breadcrumb, status and provenance, associated rows, task milestones, optional resource sparkline | Add a sparkline on machine detail only when multiple distinct samples exist. Show the time span, a numeric summary, and gaps where samples are missing. The current load endpoint provides the latest sample, so any browser-collected trend starts when the page opens. [Load endpoint](/home/cui/workspaces/fleetd/crates/scheduler/src/events.rs:871) |

Reachability, task heartbeat, task progress, and resource freshness answer different questions. A recent heartbeat supports **Reporting**. A recorded milestone supports **Progress observed**. An active task with an overdue signal can show **Check progress** when an expected cadence is documented. Reserve **Stalled** for a recorded stall or an established scheduler rule. Treat explicit fleet failures and polling failures as separate conditions.

## 3. Interaction patterns

- **Filters.** Provide labeled **Repo**, **Host**, and **Status** controls with **Clear filters** and visible result counts. Combine filters with AND logic. Label status options by entity where needed, such as **Task: awaiting review**. Keep global controller and attention status visible when results are filtered. Count links open the matching task list and name their scope. Preserve filters in the URL. On phone, use a labeled **Filters** disclosure with an applied count. When a source cannot resolve a host or repo, show how many records have unknown attribution.
- **Time windows.** Offer **1h**, **4h** by default, **12h**, and **24h** in Activity only. Show the effective start, end, and timezone. Sort by recorded event time with stable IDs for ties. Keep reading position when new records arrive and offer **Show N new events**. Use explicit dispatch and lifecycle records, queue failures with terminal timestamps, and host operations from `/v1/oplog`. `/v1/review` supplies current backlog. Show review verdicts at a recorded decision timestamp where one exists. The available dispatch, event, and operation endpoints are capped lists, so show per-source coverage when a cap prevents the requested window from being verified. [Read endpoint handlers](/home/cui/workspaces/fleetd/crates/scheduler/src/events.rs:573) · [Review records](/home/cui/workspaces/fleetd/crates/store/src/ledger.rs:1125)
- **Polling.** Start with ordinary `fetch` every **10s** for visible queue, seat, and review state, and **30s** for machine/load and the visible activity preview. Check the actual cost of the broad queue and summary responses before increasing frequency. Fetch slow-changing resource, route, and Iroh diagnostics on detail entry, then every **60s** while visible where useful. Pause background-tab polling and refresh visible sources on return, respecting an explicit operator pause. Provide **Refresh now** and **Pause updates / Resume updates**. [MDN Page Visibility API](https://developer.mozilla.org/en-US/docs/Web/API/Page_Visibility_API) · [W3C guidance on auto-updating content](https://www.w3.org/WAI/WCAG22/Understanding/pause-stop-hide.html)
- **Freshness.** Use wording such as **Controller responded · Last updated 14:32:18 · Polling every 10s**. The header timestamp is the oldest successful receipt among required core sources. Each region retains its own last-success time and source age. A failed poll shows **Refresh failed** immediately. Mark a cached snapshot **Stale** after two missed intervals for that source. Preserve the existing **over 600s** rule for machine samples, calculated from the source timestamp or server-reported age and elapsed time. Use **Freshness unknown** when source timing is missing. A successful read confirms API response at that time. Machine availability requires its own signal.
- **Phone access.** The mobile layout assumes the phone can reach an authorized dashboard origin. `127.0.0.1` on the phone refers to the phone itself. Verify which sources work through the existing access path, since some checked-in handlers are loopback-only. Show a scoped **Unavailable from this connection** state for denied sources. [Server read endpoint handlers](/home/cui/workspaces/fleetd/crates/scheduler/src/events.rs:366)

## 4. Three concrete layout concepts

### A. Ops wall

```text
+----------------------------------------------------------------------------------------------+
| fleetd    Overview  Machines  Activity        Last updated 14:32:18   Refresh now   Pause    |
+-----------------------------------------------+----------------------------------------------+
| FLEET HEALTH                                  | TASK PIPELINE                                |
| Controller | host reachability | exceptions   | Queued | Claimed | Delivered | Review        |
+-----------------------------------------------+----------------------------------------------+
| MACHINES                                      | SEATS                                        |
| Host     State    Slots    CPU  MEM  Sample    | Seat     Host      Task       Last activity |
| ...                                           | ...                                          |
+-----------------------------------------------+----------------------------------------------+
| IN-FLIGHT TASKS                               | RECENT ACTIVITY                              |
| Task    Repo    Status    Seat    Age          | Time     Event     Subject      Outcome     |
+-----------------------------------------------+----------------------------------------------+
```

**Phone.** Stack health and queue counts first. Use labeled links to the four compact previews. This concept gives a desktop operator simultaneous coverage, with more regions to scan on each visit.

### B. Attention-first

```text
+----------------------------------------------------------------------------------------------+
| fleetd    Overview  Machines  Activity        Last updated 14:32:18   Refresh now   Pause    |
+----------------------------------------------------------------------------------------------+
| NEEDS ATTENTION  3                                                                View all  |
| Fail   Review escalated      task-42       Rejected twice                              2m   |
| Warn   No recent heartbeat   seat-17      Task still claimed                           8m   |
| Stale  Load sample expired   host-08      Sampled 14m ago                                   |
+-------------------------------------------------------+--------------------------------------+
| CURRENT WORK                                          | RECENT ACTIVITY      Last 4 hours    |
| Queued 8   Claimed 12   Delivered 4   Review 2         | Time     Event             Subject  |
| Repo [All]    Host [All]    Status [All]               | 14:31    Dispatched        task-61  |
| Host       State         Slots     Seats     Sample    | 14:28    Review rejected   task-42  |
| ...                                                   | ...                                  |
| All machines                                          | Full activity                        |
+-------------------------------------------------------+--------------------------------------+
```

**Phone.** Keep controller status and exceptions first, then queue counts and a machine preview. Keep **Activity** in the main navigation and place its preview after Current work.

### C. Timeline ledger

```text
+----------------------------------------------------------------------------------------------+
| fleetd    Overview  Machines  Activity        Last updated 14:32:18   Refresh now   Pause    |
+----------------------------------------------------------------------------------------------+
| Controller responded    Current exceptions 3    Queued 8                        View current |
+--------------------------+-------------------------------------------------------------------+
| FILTERS                  | ACTIVITY                         1h   [4h]   12h   24h            |
| Machine   [All]          | Show 3 new events                                                 |
| Seat      [All]          | Time       Event               Host / seat        Task            |
| Repo      [All]          | 14:31      Dispatched          host-08 / seat-17  task-61         |
| Outcome   [All]          | 14:28      Review rejected     host-05 / seat-03  task-42         |
| Clear filters            | 14:21      Task failed         host-02 / seat-11  task-19         |
|                          | History coverage                                                  |
+--------------------------+-------------------------------------------------------------------+
```

**Phone.** Keep current health and the **View current** link above the feed. Collapse filters into a labeled disclosure and render events as two-line rows. This concept favors retrospective investigation and depends most on trustworthy event coverage.

## 5. Recommendation

Choose **B — Attention-first** for the single operator.

- Give a short status check a predictable entry point. Each exception names the affected entity, the reason it surfaced, and how long the condition has held.
- Replace **Machine resources** cards with a compact workload table. Move full CPU, memory, disk, tools, devices, and route details into the machine drill-down.
- Replace **Task pipeline**’s serialized status counts with labeled count links. Fold the **In-flight tasks** list into a single task view reached from those links or scoped to a machine or seat.
- Remove the fleet-wide **Seats** card grid from the overview. Keep seat totals and exception counts in machine rows, with full seat rows under each machine and a flat list for seats with unconfirmed hosts.
- Keep **Per-host drill-down** as the middle step in a linkable hierarchy. Add a clear path from the host’s seat to the exact assigned task wherever the data supports it.
- Add a small **Recent activity** preview beside current work. It answers the hours-scale question without requiring the operator to reconstruct history from work-in-progress lists.
- Use the same triage order on the phone. A short exception list and two-line machine rows keep the first screen useful when the operator is away from the desktop.

## 6. Design tokens

Dark-first palette. Ratios are calculated using WCAG relative luminance against the page and panel colors.

| Token | Hex | On page `#0D1117` | On panel `#161B22` | Use |
|---|---|---:|---:|---|
| Text | `#E6EDF3` | 16.02:1 | 14.64:1 | Main labels and values |
| Muted text | `#9DAAB8` | 8.00:1 | 7.31:1 | Secondary labels and ages |
| OK | `#76DBB0` | 11.29:1 | 10.32:1 | **OK**, **Reachable**, **Completed** |
| Warn | `#F2C66D` | 11.78:1 | 10.77:1 | **Blocked**, **Check progress** |
| Fail | `#FF8C9A` | 8.53:1 | 7.80:1 | **Failed**, **Stalled**, **Escalated** |
| Stale | `#A9B7C6` | 9.26:1 | 8.46:1 | **Stale** with sample age |
| Link and focus | `#80BFFF` | 9.75:1 | 8.91:1 | Underlined links and focus outline |
| Control outline | `#64748B` | 3.98:1 | 3.63:1 | Essential control boundaries |

Use direct text labels on chips and a dashed outline for stale values. Labels carry the meaning in grayscale and with color-vision differences. Keep cached values readable at full opacity. The suggested colors exceed 4.5:1 for text and 3:1 for essential non-text boundaries on the listed surfaces. Recheck any additional fill or hover background. [WCAG 2.2 contrast and use of color](https://www.w3.org/TR/wcag/#distinguishable)

Use a system sans at **12/16 px** for metadata, **13/18 px** for desktop table text, **14/20 px** for phone rows and controls, **16/24 px** for region headings, and **20/28 px** for the page heading. Use tabular figures for metrics and timestamps. Use a **4, 8, 12, 16, 24 px** spacing rhythm, **32–36 px** desktop rows, and **44 px** phone touch targets. Use at most **150 ms** for state color and border transitions, with instant changes under reduced motion.

## 7. Accessibility and performance

- **Keyboard and focus.** Use native links for drill-downs and buttons for refresh, pause, and disclosure. Let Tab reach real controls and Enter activate links. Provide **Skip to main**, visible focus, ordinary table semantics with named headers, and a labeled breadcrumb navigation landmark with `aria-current="page"` on the current link. Move focus to the detail heading on navigation and restore it on Back. Incoming data should preserve focus and the current reading position. [W3C tables tutorial](https://www.w3.org/WAI/tutorials/tables/) · [W3C breadcrumb pattern](https://www.w3.org/WAI/ARIA/apg/patterns/breadcrumb/)
- **Announcements.** Use one persistent `role="status"` region for polite announcements such as a failed manual refresh, a recovery, or a meaningful change in the exception count. Use `role="alert"` sparingly for newly confirmed loss of core visibility that requires immediate attention. Keep the tables, ledger, and changing age labels outside live regions. Apply `aria-busy` to a region during its initial load. [W3C guidance on status messages](https://www.w3.org/WAI/WCAG22/Understanding/status-messages.html)
- **Fetch and rendering.** Allow one in-flight request per source and schedule the next check after completion. Cancel obsolete detail requests, reject late responses from previous views, and back off transient failures. Keep last good data per source. Compare incoming records by stable ID and displayed fields, preserve references for unchanged rows, and update only affected regions. Isolate age labels from table rendering. Even during a 1s polling stress test, an identical payload should update freshness without making all 30 machine and roughly 150 seat rows render again. [React memoization guidance](https://react.dev/reference/react/memo)
- **Bound the visible work.** Render the 30-row machine table normally. Expand seats on demand by host. Bound the Activity preview and load a limited batch in the full ledger. Profile before introducing virtualization. During validation, check identical responses, a single-seat change, a partial outage, a long quiet task, a truncated history window, and polling while a row link has keyboard focus.