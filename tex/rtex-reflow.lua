-- rtex-reflow.lua: put the cached unit boxes back into the vertical list, let the *document's own*
-- output routine decide the pages (LaTeX's float placement included), and report where every unit's
-- rows landed.
--
-- The engine typesets one unit at a time into a box (`rtex-serve.lua`, `S.begin_compile`); a float
-- unit's content box is what `S.float_contents` unwraps. A reflow needs four things that path does
-- not have yet:
--
--   stamp(box, key)   tag every line box of a compiled unit with the unit key and the row index, so
--                     a page box can be attributed back to units after the break;
--   a cache entry     either a box to unbox (a paragraph) or a float's content box plus the
--                     environment that has to run again around it, so LaTeX's queueing
--                     (`\@deferlist`, `\@toplist`, ...) is rebuilt by the real macros;
--   reflow(units)     play every entry in document order, from page 1, and let the output routine
--                     run: no float queue snapshot is kept, replaying from the top rebuilds it;
--   placements        per unit, per page: row range and baselines, i.e. what `layout::Fragment`
--                     holds.
--
-- Pages are collected by `pre_shipout_filter`, so the engine ships the reflow's pages for real (the
-- document's output routine is untouched); a caller that does not want the pages written can blank
-- the box in the filter.
--
-- A reflow is driven from the input stream like a compile: `reflow()` prints a program, TeX runs it,
-- and the program's last token calls back into `R.done()`.
local R = {}

local tod = os.gettimeofday
local GLUE, HLIST, VLIST = node.id("glue"), node.id("hlist"), node.id("vlist")

local PAGEBOX, LOOPCOUNT = "rtexreflowpage", "rtexreflowloop"
local HTREG, DEPTHREG, GLUEREG = "rtexreflowht", "rtexreflowdepth", "rtexreflowglue"

-- Page origin: the rows are measured from the top-left of the page box this module ships, while a
-- live placement (and the capture) counts the page's 1 in + \voffset / \hoffset offset. The caller
-- sets these two and the placements come out in the same frame as the live ones.
R.top, R.left = 0, 0

R.attr_unit = nil -- luatexbase attribute number for the unit key
R.attr_row = nil  -- ... and for the row index

local out = function(s) texio.write_nl("term and log", "RF " .. s) end

local units, cur, collected, pages, on_done, t0 = nil, 0, nil, 0, nil, nil
local collecting = false

-- Called once, before the body runs. `luatexbase.new_attribute` hands back the number; `\newattribute`
-- would only give TeX the name. The two registers are plain names: tokens printed from a `\directlua`
-- are read with the document's catcodes, where `@` is not a letter.
-- `define` returns the tokens that create the module's registers. The caller prints them together
-- with its own allocations: printing them from here, in a chunk of their own, left the engine's
-- input nesting at 1 after a compile (measured: engine_robustness::errors_do_not_poison_the_server).
function R.define()
  return "\\newbox\\" .. PAGEBOX .. " \\newcount\\" .. LOOPCOUNT ..
    " \\newdimen\\" .. DEPTHREG .. " \\newdimen\\" .. HTREG .. " \\newdimen\\" .. GLUEREG .. " "
end

function R.init()
  local cct = ""
  R.attr_unit = luatexbase.new_attribute("rtex_reflow_unit")
  R.attr_row = luatexbase.new_attribute("rtex_reflow_row")
  luatexbase.add_to_callback("pre_shipout_filter", function(box)
    if collecting then R.collect_page(box) end
    return box
  end, "rtex-reflow")
end

-- Tag a compiled unit's line boxes: the unit key and the row's 1-based index within the unit (the
-- same numbering the capture's line attribute uses, so a Fragment's first_line/last_line apply).
function R.stamp(box, key)
  if not (R.attr_unit and R.attr_row) then return 0 end
  local row, n = 0, 0
  -- `box` is either a box node or the plain list a contribution capture returns
  local line = box.head or box
  while line do
    if line.id == HLIST then
      row = row + 1
      node.set_attribute(line, R.attr_unit, key)
      node.set_attribute(line, R.attr_row, row)
      n = n + 1
    end
    line = line.next
  end
  return n
end

-- Walk a page and record where each stamped line box sits.
--
-- The shipped page nests more than one layer: `\ShipoutBox` holds the page vlist, LaTeX wraps that,
-- and a paragraph's vlist can sit inside an hlist. So the walk mirrors `rtex-dl-walk.lua`'s two
-- functions instead of assuming a flat vertical list: a vertical list advances by height, an
-- horizontal list fixes the baseline for what it contains.
local function walk_v(head, page_no, y_top)
  local y = y_top
  local n = head
  while n do
    local id = n.id
    if id == HLIST then
      local baseline = y + (n.height or 0)
      local unit = R.attr_unit and node.get_attribute(n, R.attr_unit) or nil
      if unit and unit >= 0 then
        local row = R.attr_row and node.get_attribute(n, R.attr_row) or nil
        local t = collected[unit]
        if not t then t = {}; collected[unit] = t end
        t[#t + 1] = { page = page_no, row = row or 0, baseline = baseline, x = n.shift or 0,
                      width = n.width or 0, height = n.height or 0, depth = n.depth or 0 }
      elseif n.head then
        -- a wrapper box (LaTeX's page furniture): its content sits on the same baseline
        walk_h(n.head, page_no, baseline)
      end
      y = baseline + (n.depth or 0)
    elseif id == VLIST then
      walk_v(n.head, page_no, y)
      y = y + (n.height or 0) + (n.depth or 0)
    elseif id == GLUE then
      y = y + (n.width or 0)
    elseif id == node.id("rule") then
      y = y + (n.height or 0) + (n.depth or 0)
    end
    n = n.next
  end
end

function walk_h(head, page_no, baseline)
  local n = head
  while n do
    local id = n.id
    if id == HLIST then
      local unit = R.attr_unit and node.get_attribute(n, R.attr_unit) or nil
      if unit and unit >= 0 then
        local row = R.attr_row and node.get_attribute(n, R.attr_row) or nil
        local t = collected[unit]
        if not t then t = {}; collected[unit] = t end
        t[#t + 1] = { page = page_no, row = row or 0, baseline = baseline, x = n.shift or 0,
                      width = n.width or 0, height = n.height or 0, depth = n.depth or 0 }
      elseif n.head then
        walk_h(n.head, page_no, baseline)
      end
    elseif id == VLIST then
      walk_v(n.head, page_no, baseline - (n.height or 0))
    end
    n = n.next
  end
end

local dumped = 0
local function dump_items(head, d, out_lines, limit)
  local n = head
  local k = 0
  while n and k < limit do
    k = k + 1
    local id = n.id
    local t = tostring(node.type(id))
    local extra = ""
    if id == GLUE then extra = string.format("w=%.2fpt", (n.width or 0) / 65536)
    elseif id == HLIST or id == VLIST then
      extra = string.format("h=%.2f d=%.2f w=%.2f", (n.height or 0) / 65536,
        (n.depth or 0) / 65536, (n.width or 0) / 65536)
    end
    local a = R.attr_unit and node.get_attribute(n, R.attr_unit) or nil
    out_lines[#out_lines + 1] = string.format("%s%s %s%s", string.rep(".", d), t, extra,
      (a and a > 0) and (" u" .. a) or "")
    if (id == VLIST or id == HLIST) and n.head then dump_items(n.head, d + 1, out_lines, limit) end
    n = n.next
  end
end

function R.collect_page(box)
  pages = pages + 1
  if os.getenv("RTEX_REFLOW_DUMP") and pages == 1 then
    local lines = {}
    dump_items(box.head, 0, lines, 400)
    local function findpath(n, path)
      while n do
        local a = R.attr_unit and node.get_attribute(n, R.attr_unit)
        local here = path .. "/" .. tostring(node.type(n.id))
        if a and a > 0 then out("path: " .. here); return true end
        if n.head and findpath(n.head, here) then return true end
        n = n.next
      end
      return false
    end
    findpath(box.head, "")
    local f = io.open(os.getenv("RTEX_REFLOW_ITEMS") or "reflow-items.txt", "w")
    if f then
      for _, l in ipairs(lines) do f:write(l, "\n") end
      f:close()
    end
  end
  R.prev_ignore = true
  walk_v(box.head, pages, 0)
end

local function reset()
  cur, pages, collected, collecting = 0, 0, {}, true
  R.prev_ignore, R.prev_depth = true, 0
end

-- Ground truth for the tests: let the document typeset normally, stamp each paragraph's lines in
-- document order (the way rtex-capture attributes units), and collect the pages it ships. That
-- gives the positions a reflow must reproduce, from LaTeX itself rather than from a second replay.
local truth_keys = 0
-- The document calls this before each unit, so a float takes its number without its own lines being
-- stamped as a paragraph unit (which would make the oracle's numbering disagree with the reflow's).
function R.truth_unit()
  R.truth_auto = false
  truth_keys = truth_keys + 1
  return truth_keys
end

function R.truth_begin()
  reset()
  truth_keys = 0
  R.truth_auto = true
  luatexbase.add_to_callback("post_linebreak_filter", function(head)
    if R.truth_skip then return head end
    local start = head
    if start and start.id == node.id("vlist") then start = start.head end
    local unit_no = truth_keys
    if R.truth_auto ~= false then
      truth_keys = truth_keys + 1
      unit_no = truth_keys
    end
    if unit_no == 0 then unit_no = 1 end
    local row = 0
    local n = start
    while n do
      if n.id == HLIST then
        row = row + 1
        node.set_attribute(n, R.attr_unit, unit_no)
        node.set_attribute(n, R.attr_row, row)
      end
      n = n.next
    end
    return head
  end, "rtex-reflow-truth", -20000)
end
function R.truth_report(on_report)
  collecting = false
  if on_report then on_report(R.result()) end
end

-- Collect the pages the document itself ships, with the same walk: the reference a reflow has to
-- match. Used by the bench that compares a replay against LaTeX's own typesetting.
local ref_done
function R.start_reference(on_report)
  reset()
  ref_done = on_report
end
function R.finish_reference()
  collecting = false
  if ref_done then ref_done(R.result()) end
end

-- Build a cache entry from a unit's compiled box: its lines (copied and stamped with the unit key and
-- the row index) plus the vertical parameters it was typeset with. This is what the engine keeps per
-- unit after a compile (see `finish_body` in rtex-serve.lua).
function R.entry_from_box(box, key, params, parskip)
  local lines = {}
  local n = box.head
  while n do
    if n.id == HLIST then
      local c = node.copy_list(n)
      c.next = nil
      lines[#lines + 1] = c
    end
    n = n.next
  end
  for k = 1, #lines do
    node.set_attribute(lines[k], R.attr_unit, key)
    node.set_attribute(lines[k], R.attr_row, k)
  end
  return { key = key, kind = "vbox", lines = lines, params = params, parskip = parskip }
end

-- Hand unit i's k-th line to TeX as a copy, so that `\box` in the program goes through TeX's own
-- `append_to_vlist`: the glue before the line (\baselineskip - \prevdepth - height, or \topskip at
-- the top of a page) is computed by the engine for the position the line actually lands in.
local INSERT_BOX_BASE = 200   -- registers 200.. for insert material, filled before \insert

function R.insert_line(i, k)
  local u = units[i]
  if not u or not u.lines or not u.lines[k] then return end
  local c = node.copy_list(u.lines[k])
  c.next = nil
  tex.box[INSERT_BOX_BASE + k] = c
end

function R.next_line(i, k)
  local t_a = tod()
  local u = units[i]
  if not u then return end
  local n = u.lines and u.lines[k]
  if os.getenv("RTEX_REFLOW_BISECT") and i == 1 and k <= 2 then
    out(string.format("next_line(%d,%d): #lines=%s lines[1]=%s lines[k]=%s", i, k,
      tostring(u.lines and #u.lines), tostring(u.lines and u.lines[1]), tostring(n)))
  end
  if not n then return end
  local c = node.copy_list(n)
  c.next = nil
  if os.getenv("RTEX_REFLOW_BISECT") and k == 1 then
    -- the mode TeX is in when the first line of a unit is handed over, read from Lua so no TeX
    -- conditional is involved
    local mode = tex.nest[0] and tex.nest[0].mode
    out(string.format("unit %d line 1: mode=%s prevdepth=%s", i, tostring(mode),
      tostring(tex.dimen.prevdepth)))
  end
  tex.box[2] = c
end

-- Hand unit i's box to TeX as a copy (contributing a box consumes it; the cache must survive).
function R.next_unit(i)
  local u = units[i]
  if not u then return end
  local c = node.copy_list(u.box)
  if os.getenv("RTEX_INSERT_NOCOPY") == "1" and u.kind == "insert" then c = u.box end
  tex.box[2] = c
  t_copy = (t_copy or 0) + (tod() - t_a)
  if os.getenv("RTEX_INSERT_TRACE") == "1" then
    out(string.format("next_unit(%d): kind=%s box2 h=%s d=%s head=%s", i, tostring(u.kind),
      tostring(tex.box[2] and tex.box[2].height), tostring(tex.box[2] and tex.box[2].depth),
      tostring(tex.box[2] and tex.box[2].head ~= nil)))
  end
  -- float and insert material is a box handed to TeX as it is: no glue of ours
  if u.kind == "float" or u.kind == "insert" then return end
  -- the depth of the box's last line: what \par leaves in \prevdepth, and what decides the glue
  -- before the next contribution
  local first = c.head
  local last = c.head
  while last and last.next do last = last.next end
  local h1 = (first and first.height) or 0
  local d = (last and last.depth) or 0
  tex.sprint("\\" .. HTREG .. "=" .. tostring(h1) .. "sp ")
  tex.sprint("\\" .. DEPTHREG .. "=" .. tostring(d) .. "sp ")
  -- TeX's own rule (append_to_vlist): at the top of a page \topskip; otherwise \baselineskip
  -- minus the previous depth and this line's height, or \lineskip when that is too tight.
  local bs = tex.skip.baselineskip and tex.skip.baselineskip.width or 0
  local ls = tex.dimen.lineskip or 0
  local lsl = tex.dimen.lineskiplimit or 0
  local ts = tex.dimen.topskip or 0
  local g
  if u.glued then
    -- the contribution's own leading glue is cached; at the top of a page TeX would have used
    -- \topskip instead, so replace it with the difference
    -- cached leading glue is (baselineskip - h1); at the top of a page TeX uses \topskip
    if R.prev_ignore then g = ts - bs else g = 0 end
  elseif R.prev_ignore then
    g = ts - h1
    if g < 0 then g = 0 end
  else
    g = bs - R.prev_depth - h1
    if g < lsl then g = ls end
  end
  tex.sprint("\\" .. GLUEREG .. "=" .. tostring(g) .. "sp ")
  R.prev_depth = d
  R.prev_ignore = false
end

-- The cache entry a reflow needs is not the unit's box: it is the vertical list TeX produced for
-- it — the glue before the first line (\topskip at a page top, \baselineskip minus the previous
-- depth otherwise), the lines with their interline glue, the interline penalty and \parskip. That
-- list cannot be recomputed at replay time without disagreeing with the document, so the recording
-- pass takes it from the page list, read-only: remember the page's tail, let the unit run, copy
-- whatever was appended. Nothing of TeX's own list is modified.
function R.snapshot_page_tail()
  return tex.lists.page_tail
end

-- Capture a unit's contribution from the page list, read-only: remember where the page ended, let
-- the unit run, and copy what TeX appended. The pointer is compared by identity (`==` works for
-- node userdata; it is using one as a *table key* that does not).
--
-- A unit whose contribution is split by a page break cannot be cached as one entry, so the capture
-- says so (`split`) instead of returning half a contribution: the caller then treats that unit as
-- not reusable.
local pending = nil

-- `tex.lists.page_tail` is not readable in this engine (it comes back nil), so the tail is found by
-- walking. Node userdata compares equal by identity, which is all this needs.
function R.mark()
  local n = tex.lists.page_head
  local last = nil
  while n do last = n; n = n.next end
  return last
end

function R.take(mark)
  local head = tex.lists.page_head
  if not head then return nil, "empty page" end
  if mark == nil then
    -- the unit began on a fresh page: everything now in the page is its own
    if pending then
      local c = node.copy_list(head)
      pending = nil
      return c, "split"
    end
    return node.copy_list(head), nil
  end
  local n = head
  while n and n ~= mark do n = n.next end
  if n then
    if pending then
      -- the head of this unit went out with the previous page
      local c = node.copy_list(n.next)
      pending = nil
      return c, "split"
    end
    return node.copy_list(n.next), nil
  end
  -- the mark is no longer in the page: the unit started on a page that has shipped
  pending = true
  return node.copy_list(head), "split"
end

-- One unit's contribution, as tokens. A float re-runs its environment, so LaTeX creates the float
-- box, applies the placement spec and queues it — with the cached content inside instead of the
-- typeset body. Everything else is vertical material.
-- The unit's lines, one \box2 each. The first needs no \par (we are in vertical mode right after
-- the previous unit's material); the rest do, because \box2 leaves TeX in horizontal mode.
local function line_tokens(u, i)
  local parts = {}
  -- The vertical parameters in force when the unit was typeset. A cache of lines must carry them:
  -- the glue between two units comes from the values in force *there*, and a document may change
  -- them between units (\small, \setlength{\parskip}, a list environment).
  if u.params and os.getenv("RTEX_PARAM_APPLY") ~= "0" then parts[#parts + 1] = u.params end
  for k = 1, #u.lines do
    local lead = (k == 1) and "" or "\\par"
    if R.fn_line and os.getenv("RTEX_REFLOW_DIRECTLUA") ~= "1" then
      parts[#parts + 1] = lead .. "\\luafunction" .. R.fn_line .. " \\box2"
    else
      parts[#parts + 1] = string.format(lead .. "\\directlua{R_reflow_line(%d,%d)}\\box2", i, k)
    end
  end
  return table.concat(parts, " ")
end

local function contribution(u, i, next_parskip)
  if u.kind == "float" then
    -- A float's content box inside the environment that produced it: LaTeX's own float machinery
    -- (\@xfloat, \@cflt, \@deferlist) applies the placement spec and queues it.
    return string.format("\\directlua{R_reflow_box(%d)}\\begin{%s}%s\\box2\\end{%s}", i, u.env,
      u.spec or "", u.env)
  end
  if u.kind == "insert" and not u.lines then
    -- an insert whose content is cached as a box (its height is the distance to the last baseline,
    -- which is what the page builder's insert accounting uses)
    return string.format("\\directlua{R_reflow_box(%d)}\\insert\\%s{\\box2}", i, u.cls or "footins")
  end
  if u.kind == "insert" then
    -- Insert material (footnotes, margin notes). The class decides where the page builder puts it
    -- (`\skip`/`\dimen`/`\count` of the class are the document's). The lines are put into their own
    -- box registers *before* the insert and handed over as boxes: material set inside the insert's
    -- argument only ever contributes its first box (measured), while boxes from registers contribute
    -- their height and depth correctly.
    local fills, boxes = {}, {}
    for k = 1, #u.lines do
      fills[#fills + 1] = string.format("\\directlua{R_insert_line(%d,%d)}", i, k)
      boxes[#boxes + 1] = string.format("\\box%d", INSERT_BOX_BASE + k)
    end
    local contrib = table.concat(fills, " ") .. "\\insert\\" .. (u.cls or "footins") ..
      "{" .. table.concat(boxes, " ") .. "}"
    if os.getenv("RTEX_INSERT_PLAIN") == "1" then
      contrib = contrib ..
        "\\message{PLAIN-BEFORE: goal=\\the\\pagegoal total=\\the\\pagetotal}" ..
        "\\insert\\footins{\\box5}" ..
        "\\message{PLAIN-AFTER: goal=\\the\\pagegoal total=\\the\\pagetotal}"
    end
    return contrib
  end
  -- A paragraph: its parameters (the unit's own \baselineskip, \parskip, \lineskip, \topskip — a
  -- document may change them between units), its lines, then what \par leaves behind. TeX computes
  -- every inter-line glue from the position the line actually lands in.
  -- The \parskip in the gap is the one in force where the *next* unit starts: a \setlength
  -- between two paragraphs shows up there (measured), and it is emitted once, here, with no
  -- leading glue of its own.
  local tail = " \\penalty\\interlinepenalty"
  if next_parskip then
    -- the \parskip glue in the gap, as a literal dimension: a \setlength between two paragraphs
    -- shows up with the value in force where the *next* one starts (measured on TeX's own list)
    tail = tail .. " \\vskip" .. next_parskip
  else
    tail = tail .. " \\vskip\\parskip"
  end
  return line_tokens(u, i) .. tail
end

-- The program: from page 1, every contribution in order, the document's own output routine deciding
-- the pages. The page state the reflow moves (`\c@page`, the float lists) is saved and restored: a
-- reusing pass replays from the top next time, so nothing about the float queue has to be kept.
local function program(list, vsize, done_fn, count)
  local parts = {
    -- (no \begingroup: LaTeX's \clearpage inside a group does not ship the page it is on, and the
    -- pages of the reflow are the answer)
    -- a reflow starts from vertical mode: the material it contributes is vertical. `\par` alone is
    -- not enough: the program is read while the document may be mid-paragraph.
    "\\ifhmode\\message{RTEX-REFLOW-HMODE}\\fi",
    -- the float registers are kernel names: @ has to be a letter while the program is read
    "\\catcode`\\@=11",
    -- The page builder starts a page with \prevdepth at "ignore", which is what makes its first line
    -- take \topskip. Setting that here was measured to be worse (20.5 pt too low against the
    -- oracle, against 13.6 pt without), so the state is left to whatever the document left and the
    -- remaining offset is an open item — see REFLOW-BENCH.md.
    "\\" .. LOOPCOUNT .. "=\\c@page",
    -- \vsize only: TeX starts the page itself when the first box arrives, and that is what makes it
    -- account an insert in \pagegoal. Forcing \pagegoal=\vsize beforehand tells TeX the page has
    -- already started, and an insert then contributes nothing (measured: 541.40 pt before and after).
    -- \vsize, and \pagetotal back to zero: in the engine the page may still hold material from
    -- earlier compiles. \pagegoal is deliberately NOT set — forcing it stops TeX accounting inserts.
    string.format("\\vsize=%dsp\\relax \\pagetotal=0pt", vsize),
    -- LaTeX keeps the column height and the margin-note state in its own registers; a page that is
    -- about to be built from scratch starts with all of them at their page-top values
    (os.getenv("RTEX_NO_LATEX_REGS") == "1") and "" or
    "\\@colht=\\vsize \\@colroom=\\vsize \\@colht=\\vsize",
    "\\global\\@mparbottom=\\z@ \\global\\@textfloatsheight=\\z@ \\global\\deadcycles=\\z@",
    "\\global\\let\\@deferlist\\@empty \\global\\let\\@dbldeferlist\\@empty",
    "\\global\\let\\@toplist\\@empty \\global\\let\\@midlist\\@empty \\global\\let\\@botlist\\@empty",
  }
  if os.getenv("RTEX_MODE_TRACE") == "1" then
    local probed = {}
    for i = 1, #parts do
      probed[#probed + 1] = parts[i]
      probed[#probed + 1] = "\\directlua{RF.mode(\"part" .. i .. "\")}"
    end
    parts = probed
  end
  if os.getenv("RTEX_MINIMAL_PROGRAM") == "1" then
    parts = {}
  end
  if os.getenv("RTEX_REFLOW_DIAG") == "1" then
    parts[#parts + 1] = "\\message{RF-START: goal=\\the\\pagegoal total=\\the\\pagetotal vsize=\\the\\vsize}"
  end
  local limit = tonumber(os.getenv("RTEX_REFLOW_UNITS") or "") or #list
  if limit > #list then limit = #list end
  for i = 1, limit do
    local nxt = list[i + 1]
    parts[#parts + 1] = contribution(list[i], i, nxt and nxt.parskip)
  end
  -- the replay is done when the material is in the list; `\clearpage` below ships it, which is a
  -- different cost (LaTeX's output routine and the PDF writer, per page)
  parts[#parts + 1] = (R.fn_mark and os.getenv("RTEX_REFLOW_DIRECTLUA") ~= "1")
    and ("\\luafunction" .. R.fn_mark .. " ") or "\\directlua{R_reflow_mark()}"
  parts[#parts + 1] = "\\clearpage"
  parts[#parts + 1] = "\\global\\c@page=\\" .. LOOPCOUNT
  parts[#parts + 1] = (R.fn_done and os.getenv("RTEX_REFLOW_DIRECTLUA") ~= "1")
    and ("\\luafunction" .. R.fn_done .. " ") or ("\\directlua{" .. done_fn .. "()}")
  return table.concat(parts, "\n")
end

-- Print the reflow program. Called from a `\directlua` in vertical mode, the way `S.begin_compile`
-- runs: TeX executes the program next, and `on_done(result)` is called from its last token.
--
-- `entries` is an array in document order of
--   { key = <unit key>, kind = "vbox"|"float", box = <node>, env = "figure", spec = "[t]" }
function R.reflow(entries, opts)
  -- one reflow at a time: the program runs inside TeX, and the serve may be asked for another one
  -- while it does (a live result asks for a reflow). A nested replay would reset the cursor and the
  -- outer one would contribute nothing.
  if R.busy then return false end
  R.busy = true
  opts = opts or {}
  units = entries
  on_done = opts.on_done
  -- page origin, so the placements come out in the frame the live ones use (see R.top above)
  R.top = tonumber(opts.top) or 0
  R.left = tonumber(opts.left) or 0
  reset()
  t0 = tod()
  -- the callbacks are looked up as globals from the tokens the program prints
  _G.R_reflow_box = R.next_unit
  _G.R_reflow_line = R.next_line
  _G.R_insert_line = R.insert_line
  _G.R_reflow_done = function() R.done() end
  _G.R_reflow_mark = R.mark_time
  R.slots()
  queue, qhead, qcalls = {}, 1, 0
  for i = 1, #entries do
    local e = entries[i]
    if e.kind == "vbox" and e.lines then
      for k = 1, #e.lines do queue[#queue + 1] = { u = i, k = k } end
    end
  end
  local vsize = opts.vsize or tex.dimen.textheight or tex.dimen.vsize
  if os.getenv("RTEX_REFLOW_DUMP") then
    out("mode before program: " .. tostring(status and status.mode) ..
      " nest=" .. tostring(tex.nest and tex.nest.ptr))
  end
  local prog = program(entries, vsize, "R_reflow_done", 0)
  local out_path = os.getenv("RTEX_REFLOW_PROGRAM_OUT")
  if out_path then
    local f = io.open(out_path, "w")
    if f then f:write(prog); f:close() end
  end
  if os.getenv("RTEX_REFLOW_DUMP") then out("program:\n" .. prog) end
  -- The program goes through a file. Measured: printing the same text with `tex.print` leaves an
  -- `\insert` unaccounted (the note lands 11.47 pt low, and its material never reaches the insert
  -- box), while reading the identical text with `\input` reproduces the document exactly. The
  -- transport is the difference, so the program is written next to the job and read back.
  -- The file name is a hash of the program: two reflows (different documents, different edits) never
  -- collide, and the same program reuses the same name.
  local h = 2166136261
  for i = 1, #prog do
    h = (h * 16777619 + prog:byte(i)) % 4294967296
  end
  local path = os.getenv("RTEX_REFLOW_PROGRAM")
    or string.format("rtex-reflow-%08x.tex", h)
  local f = assert(io.open(path, "w"))
  f:write(prog)
  f:close()
  -- removed as soon as the program has been read (`\input` reads it whole): the file is written
  -- next to the job, which for the engine is the project directory
  R.program_path = path
  tex.print("\\input{" .. path .. "}")
end

function R.result()
  local per_unit, rows = {}, 0
  for the, list in pairs(collected) do
    if R.top ~= 0 or R.left ~= 0 then
      local moved = {}
      for i, r in ipairs(list) do
        moved[i] = { page = r.page, row = r.row, baseline = r.baseline + R.top, x = r.x + R.left,
                     width = r.width, height = r.height, depth = r.depth }
      end
      list = moved
    end
    per_unit[the] = list
    rows = rows + #list
  end
  local t1 = tod()
  return { placements = per_unit, page_count = pages, rows = rows,
           units = units and #units or 0, ms = t0 and (t1 - t0) * 1000 or 0,
           -- the replay alone, and what `\clearpage` then cost to ship the pages
           replay_ms = (t0 and t_mark) and (t_mark - t0) * 1000 or 0,
           ship_ms = (t_mark and t1) and (t1 - t_mark) * 1000 or 0 }
end

-- The program hands the boxes over one call at a time. `\directlua{...}` compiles a chunk per call,
-- which in the engine's Lua state costs ~90 µs a line; `\luafunction<N>` calls a registered function
-- instead, and the contributions are in document order anyway, so a cursor is enough.
-- `queue`/`qhead` are plain globals: `R.reflow` fills them and `R.cursor` (defined below) consumes
-- them. A `local` here would be a different variable from the one `R.reflow` assigns.
queue, qhead = {}, 1

function R.cursor()
  qcalls = (qcalls or 0) + 1
  local e = queue[qhead]
  if not e then return end
  qhead = qhead + 1
  local u = units[e.u]
  local n = u and u.lines and u.lines[e.k]
  if not n then return end
  local t_a = tod()
  local c = node.copy_list(n)
  c.next = nil
  tex.box[2] = c
  t_copy = (t_copy or 0) + (tod() - t_a)
end

function R.slots()
  if R.fn_line then return end
  -- `#fns` is not the last index (the table has holes: the serve keeps its own slots), so the
  -- highest one is found explicitly — taking `#fns + 1` overwrote the serve's callbacks
  local fns = lua.get_functions_table()
  local max = 0
  for k in pairs(fns) do
    if type(k) == "number" and k > max then max = k end
  end
  local function slot(fn)
    max = max + 1
    fns[max] = fn
    return max
  end
  R.fn_line = slot(function() R.cursor() end)
  R.fn_mark = slot(function() R.mark_time() end)
  R.fn_done = slot(function() R.done() end)
end

-- Called by the program just before `\clearpage`: from here on the time is shipping, not replaying.
function R.mark_time() t_mark = tod() end

-- Time spent inside `next_line` (the node copy), so the replay's cost can be split between the Lua
-- side and TeX appending the boxes.
function R.copy_ms() return (t_copy or 0) * 1000 end

function R.queue_state()
  return string.format("units %d, queue %d, cursor calls %d",
    units and #units or -1, #queue, qcalls or 0)
end

function R.busy_state() return R.busy == true end

function R.done()
  R.busy = false
  if R.program_path then
    os.remove(R.program_path)
    R.program_path = nil
  end
  collecting = false
  local r = R.result()
  if on_done then
    local ok, err = pcall(on_done, r)
    if not ok then out("done callback failed: " .. tostring(err)) end
  end
end

-- Report TeX's mode from Lua (no TeX conditional involved): a diagnostic for the insert work.
-- let a caller hand the units to the module without going through R.reflow (tests)
function R.units_set(entries) units = entries end

function R.mode(tag)
  local n = tex.nest[0]
  out(string.format("mode[%s]=%s nest=%s", tag, tostring(n and n.mode), tostring(tex.nest.ptr)))
end

return R
