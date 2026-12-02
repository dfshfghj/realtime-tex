-- Live-only cache for independent, top-level statements of a standalone TikZ unit.
-- Reuse the actual TeX nodes, including arrowheads and graphics-state whatsits.
local M = {}
local find, match, sub = string.find, string.match, string.sub
local concat = table.concat
local DIM = {"pgf@picminx", "pgf@picminy", "pgf@picmaxx", "pgf@picmaxy"}
local EMPTY_EXTENT = 16000 * 65536 -- PGF initializes picture bounds at +/- 16000 pt.
local EMPTY = {EMPTY_EXTENT, EMPTY_EXTENT, -EMPTY_EXTENT, -EMPTY_EXTENT}
local MAX_NODES, MAX_PATH_NODES, MAX_ENTRIES = 24000, 6000, 96
local MAX_SOURCE_BYTES = 128 * 1024
local debug_cache = os.getenv("RTEX_TRACE")
local function reject(reason)
  if debug_cache then texio.write_nl("log", "tikz cache bypass: " .. reason) end
end
local function words(text)
  local out = {}
  for w in text:gmatch("[%w_]+") do out[w] = true end
  return out
end

local switches = {
  ["->"] = true, ["<-"] = true, ["<->"] = true,
  ["-Stealth"] = true, ["Stealth-"] = true, ["Stealth-Stealth"] = true,
  ["very thin"] = true, ["ultra thin"] = true, ["semithick"] = true,
  ["very thick"] = true, ["ultra thick"] = true,
}
for k in pairs(words("thin thick solid dashed dotted")) do switches[k] = true end
local numeric = words("scale xscale yscale rotate samples")
local geometry = words("rectangle circle ellipse cycle controls and pt bp cm mm")
local path_commands = words("draw fill filldraw")
local dimensional = words("pt bp cm mm")
local anchors = {above=true, below=true, left=true, right=true,
                 ["above left"]=true, ["above right"]=true, ["below left"]=true, ["below right"]=true}
local hooks = {"every path", "every plot", "every picture", "every scope", "every node", "every coordinate"}
local state_macros = {"pgf@pt@aa", "pgf@pt@ab", "pgf@pt@ba", "pgf@pt@bb", "tikz@plot@domain",
                      "tikz@plot@samples", "pgf@start@tip@sequence", "pgf@end@tip@sequence", "current@color"}
local state_dims = {"pgf@pt@x", "pgf@pt@y", "pgf@xx", "pgf@xy", "pgf@yx", "pgf@yy", "pgflinewidth"}

local function number(value)
  return value ~= "" and value:match("^[+-]?%d*%.?%d+$")
end

local function coordinate(value)
  local amount, unit = value:match("^%s*([+%-%.%d]+)%s*([a-z]*)%s*$")
  return amount and number(amount) and (unit == "" or dimensional[unit])
end

local function depend(deps, kind, name)
  deps[kind .. name] = {kind, name}
  return true
end

local function color(deps, src)
  local name = src:match("^([%a][%w%-]*)!%d+$")
  if name then depend(deps, "color", "white") end
  name = name or src:match("^[%a][%w%-]*$")
  return name and depend(deps, "color", name)
end

local function options(src, scope, deps)
  if not src or src == "" then return true end
  for entry in src:gmatch("[^,]+") do
    entry = entry:match("^%s*(.-)%s*$")
    local key, val = entry:match("^(.-)%s*=%s*(.-)%s*$")
    if scope == "node" and key == "font" then
      local font = val:match("^\\(%a+)$")
      if not font then return false end
      depend(deps, "size", font)
    elseif scope == "node" and anchors[entry] then
      -- Position an unnamed label relative to its own anchor.
    elseif scope ~= "node" and key == "domain" then
      local a, b = val:match("^(.-):(.-)$")
      if not a or not number(a) or not number(b) then return false end
    elseif scope ~= "node" and numeric[key] then
      if not number(val) then return false end
    elseif key == "line width" and scope == "path" then
      local amount, unit = val:match("^([%d%.]+)%s*([a-z]+)$")
      if not amount or not number(amount) or not dimensional[unit] then return false end
    elseif (key == "draw" or key == "fill") and scope == "path" then
      if not color(deps, val) then return false end
    elseif scope ~= "picture" and ((scope == "path" and switches[entry]) or color(deps, entry)) then
      -- Named colors are resolved in the live TeX context before reuse.
    else
      return false
    end
  end
  return true
end

-- Text is literal, and math control sequences must resolve to primitive symbols
-- or standard LaTeX operator definitions. Arbitrary macro bodies can read or
-- modify TeX state that the drawing node list does not capture.
local function label(src, deps, variable)
  local rest = src:gsub("\\(%a+)", function(name)
    if name ~= variable then depend(deps, "math", name) end
    return "0"
  end)
  return not rest:find("[^%w%s%.,+%-%*/^_(){}$:=<>]")
end

local function label_suffix(body, deps, variable)
  local first = body:find("%f[%a]node%f[^%a]")
  if not first then return body end
  local opts, text = body:match("^node%s*%[([^%[%]]*)%]%s*(%b{})%s*;$", first)
  if not opts then text = body:match("^node%s*(%b{})%s*;$", first) end
  if text and options(opts, "node", deps) and label(text, deps, variable) then return sub(body, 1, first - 1) .. ";" end
end

local function pure_path(body, deps, variable)
  if body:sub(1, 1) == "[" then
    local opt, rest = body:match("^%[([^%[%]]*)%]%s*(.*)$")
    if not rest or not options(opt, "path", deps) then return false end
    body = rest
  end
  if body:match("^plot%s*%(") then
    local expression = body:match("^plot%s*%(%s*\\x%s*,%s*(%b{})%s*%)%s*;$")
    if not expression then return false end
    expression = sub(expression, 2, -2)
    local arithmetic = expression:gsub("\\x%f[^%a]", "0")
    if arithmetic:match("^[%d%s%+%-%*%/%^%.%(%)]+$") then return true end
    local fn = expression:match("^%s*(%a+)%s*%(%s*\\x%s+r%s*%)%s*$")
    return fn == "sin" or fn == "cos" or fn == "tan"
  end
  body = label_suffix(body, deps, variable)
  if not body then return false end
  if not body:match("^%(") or body:find("[^%a%d%s%.,%+%-%(%);]") then return false end
  local right = 0
  for first, point, after in body:gmatch("()(%b())()") do
    local x, y = point:match("^%(([^,]+),([^,]+)%)$")
    if not (x and coordinate(x) and coordinate(y)) then
      -- A single number can also be a node name. Accept it only as a radius.
      local prefix = sub(body, right, first - 1)
      if not prefix:match("%f[%a]circle%s*$") or not coordinate(sub(point, 2, -2)) then return false end
    end
    right = after
  end
  for word in body:gmatch("%a+") do
    if not geometry[word] then return false end
  end
  return true
end

local function independent(src, deps, variable, in_loop)
  local cmd, body = src:match("^\\(%a+)%s*(.*)$")
  if path_commands[cmd] or cmd == "path" then return pure_path(body, deps, variable) end
  if cmd == "node" then
    local opt, rest = body:match("^%[([^%[%]]*)%]%s*(.*)$")
    local point, content = (rest or body):match("^at%s*(%b())%s*(%b{})%s*;$")
    return point and options(opt, "node", deps) and pure_path(point .. ";", deps) and label(content, deps, variable)
  end
  if cmd == "foreach" and not in_loop then
    -- A literal list, with a numeric first variable and optional label variable.
    -- With no foreach options the loop cannot export values through remember.
    local axis, bound_label, values, drawing = body:match("^\\(%a+)%s*/%s*\\(%a+)%s+in%s*(%b{})%s*(.*)$")
    if not axis then axis, values, drawing = body:match("^\\(%a+)%s+in%s*(%b{})%s*(.*)$") end
    if not axis or axis == bound_label then return false end
    depend(deps, "binder", axis)
    if bound_label then depend(deps, "binder", bound_label) end
    if drawing:sub(1, 1) == "{" then drawing = drawing:match("^{%s*(.-)%s*}%s*$") end
    if not drawing then return false end
    for row in (sub(values, 2, -2) .. ","):gmatch("([^,]*),") do
      local x, v = row:match("^%s*([+%-%.%d]+)%s*/%s*(.-)%s*$")
      if bound_label then
        if not x or not number(x) or not label(v, deps) then return false end
        if v:find("[/{}]") and not v:match("^%b{}$") then return false end
      elseif not number(row:match("^%s*(.-)%s*$")) then return false end
    end
    local geometry_source = drawing:gsub("\\" .. axis .. "%f[^%a]", "0")
    return independent(geometry_source, deps, bound_label, true)
  end
end

-- Byte spans in the original unit. Bind the replay marker to the span itself so
-- that nested TikZ executions and added/removed statements cannot shift a lookup.
local function statements(body)
  local spans = {}
  local i, start, brace, paren, bracket = 1, nil, 0, 0, 0
  local function append(last)
    local src, deps = sub(body, start, last), {}
    if not independent(src:gsub("%%[^\r\n]*", ""), deps) then return false end
    spans[#spans + 1] = {first = start, last = last, src = src, deps = deps}
    start = nil
    return true
  end
  while i <= #body do
    local ch = sub(body, i, i)
    if ch == "%" then
      i = find(body, "\n", i + 1, true) or (#body + 1)
    else
      if not start and not match(ch, "%s") then start = i end
      if ch == "\\" and not match(sub(body, i + 1, i + 1), "%a") then
        i = i + 1 -- escaped delimiter
      elseif ch == "{" then brace = brace + 1
      elseif ch == "}" then
        brace = brace - 1
        if brace == 0 and paren == 0 and bracket == 0 and match(body, "^\\foreach%s", start) then
          append(i) -- A braced loop may end without a trailing semicolon.
        end
      elseif brace == 0 then
        if ch == "(" then paren = paren + 1
        elseif ch == ")" then paren = paren - 1
        elseif ch == "[" then bracket = bracket + 1
        elseif ch == "]" then bracket = bracket - 1
        elseif ch == ";" and paren == 0 and bracket == 0 then
          if not append(i) then return nil end
        end
      end
      if brace < 0 or paren < 0 or bracket < 0 then return nil end
      i = i + 1
    end
  end
  if not start then return spans end
end

function M.prepare(source, context_key)
  -- ^^ notation is expanded before tokenization, so byte boundaries are unreliable.
  if #source > MAX_SOURCE_BYTES or find(source, "^^", 1, true) then return source end
  local _, start = find(source, "^%s*\\begin{tikzpicture}")
  local finish = find(source, "\\end{tikzpicture}%s*$")
  if not start or not finish or finish <= start then return source end
  local opt, after = match(source, "^%s*%[([^%[%]{}\\%%]*)%]()", start + 1)
  local deps = {}
  if opt then
    if not options(opt, "picture", deps) then return source end
    start = after - 1
  end
  local body = sub(source, start + 1, finish - 1)
  local spans = statements(body)
  if not spans then return source end
  local scope = context_key .. "\0" .. sub(source, 1, start)
  local plans, parts, from = {}, {sub(source, 1, start)}, 1
  for _, p in ipairs(spans) do
    plans[#plans + 1] = p
    parts[#parts + 1] = sub(body, from, p.first - 1)
    parts[#parts + 1] = "\\rtexTikzPath{" .. #plans .. "}{" .. p.src .. "}"
    from = p.last + 1
    local names = {}
    for key, dep in pairs(p.deps) do
      deps[key] = dep
      names[#names + 1] = key
    end
    table.sort(names)
    p.dep_names = names
  end
  if #plans == 0 then return source end
  parts[#parts + 1] = sub(body, from)
  parts[#parts + 1] = sub(source, finish)
  return concat(parts), {
    scope = scope, plans = plans, deps = deps, staged = {}, size = 0, entries = 0, hits = 0, misses = 0,
  }
end

local function bbox()
  return {tex.dimen[DIM[1]], tex.dimen[DIM[2]], tex.dimen[DIM[3]], tex.dimen[DIM[4]]}
end

local function set_bbox(b)
  for i, dim in ipairs(DIM) do tex.setdimen("global", dim, b[i]) end
end

local function include(a, b)
  set_bbox({math.min(a[1], b[1]), math.min(a[2], b[2]), math.max(a[3], b[3]), math.max(a[4], b[4])})
end

local wh = {}
for id, name in pairs(node.whatsits()) do wh[name] = id end
local types = {}
for id, name in pairs(node.types()) do types[name] = id end
local pdf_ops = words("q Q m l c h S s f F B b n w j J M d cm g G rg RG k K re v y")

local function drawable(head, count, limit)
  for n in node.traverse(head) do
    count = count + 1
    if count > limit then return nil end
    if n.id == types.hlist or n.id == types.vlist then
      count = drawable(n.head, count, limit)
      if not count then return nil end
    elseif n.id == types.whatsit then
      if n.subtype == wh.pdf_literal then
        local data = n.data
        if n.mode ~= 0 or type(data) ~= "string" or data:find("[^%a%d%s%.%+%-%[%]*]") then return nil end
        for op in data:gmatch("%a+") do
          if not pdf_ops[op] then return nil end -- resource-dependent or opaque operators
        end
      elseif n.subtype ~= wh.pdf_colorstack then
        return reject("whatsit " .. n.subtype)
      end
    elseif n.id == types.glue then
      if n.leader then return nil end
    elseif n.id == types.rule then
      if n.subtype ~= 0 then return reject("special rule " .. n.subtype) end
    elseif n.id ~= types.kern and n.id ~= types.dir and n.id ~= types.glyph and n.id ~= types.math
        and n.id ~= types.penalty then
      return reject("node " .. node.type(n.id))
    end
  end
  return count
end

local cache, order, total = {}, {}, 0

local special_catcodes = { [32] = 10, [35] = 6, [36] = 3, [37] = 14, [38] = 4,
                           [92] = 0, [94] = 7, [95] = 8, [123] = 1, [125] = 2 }

local function standard_catcodes()
  for i = 32, 125 do
    if i ~= 64 then -- @ is never accepted in a drawing statement
      local letter = (i >= 65 and i <= 90) or (i >= 97 and i <= 122)
      if tex.getcatcode(i) ~= (special_catcodes[i] or (letter and 11 or 12)) then return false end
    end
  end
  return true
end

local function dependency(dep)
  local kind, name = dep[1], dep[2]
  if kind == "binder" then return not token.is_defined(name) and "unbound" or nil end
  if kind == "color" then
    local key = "pgfk@/tikz/" .. name
    if token.is_defined(key .. "/.@cmd") or token.is_defined(key) then return nil end
    return token.get_macro("\\color@" .. name) or token.get_macro("color@" .. name)
  end
  local t = token.create(name)
  if kind == "math" and t.cmdname == "math_given" then return tostring(t.mode) end
  local body = token.get_macro(name)
  if not body then return nil end
  if body:match("^\\protect%s+\\" .. name .. "%s+$") then body = token.get_macro(name .. " ") end
  if not body then return nil end
  if kind == "math" then
    local limits = body:match("^\\mathop%s*{\\operator@font%s+[%a%s]+}\\(%a+)%s*$")
    if limits == "limits" or limits == "nolimits" then return body end
    if body:match("^\\qopname%s+\\relax%s+[om]{[%a%s]+}%s*$") then return body end
  end
  if kind == "size" then
    local size, skip = body:match("^\\@setfontsize%s+\\" .. name .. "%s+(%S+)%s+(%S+)%s*$")
    if size then
      local a = size:sub(1, 1) == "\\" and token.get_macro(size:sub(2)) or size
      local b = skip:sub(1, 1) == "\\" and token.get_macro(skip:sub(2)) or skip
      if a and b and number(a) and number(b) then return body .. ":" .. a .. ":" .. b end
    end
  end
end

local function state()
  local key = token.get_macro
  -- Skip pictures with custom path hooks. Empty PGF style commands contain only
  -- the parameter and the keysalso expansion of an empty key list.
  for _, name in ipairs(hooks) do
    local style = key("pgfk@/tikz/" .. name .. "/.@cmd")
    if style and not style:gsub("%s+", ""):match("^\\pgfkeysalso{}$") then return reject("hook " .. name .. " " .. style) end
  end
  local values = {}
  for _, name in ipairs(state_macros) do
    values[#values + 1] = key(name) or ""
  end
  for _, name in ipairs(state_dims) do
    values[#values + 1] = tostring(tex.dimen[name])
  end
  return concat(values, "\0")
end

-- Returns true when the native nodes were replayed; on a miss record the
-- contribution to the picture bounds independent of paths before it.
function M.begin(run, id)
  if not run or run.active or not run.plans[id] then return false, false end
  local context = state()
  if not context then return false, false end
  if run.values == nil then
    if not standard_catcodes() then run.values = false; return false, false end
    run.values = {}
    for key, dep in pairs(run.deps) do
      local value = dependency(dep)
      if not value then reject(key); run.values = false; break end
      run.values[key] = value
    end
  end
  if not run.values then return false, false end
  local ptr = tex.nest.ptr
  local top = tex.nest[ptr]
  local p, values = run.plans[id], {}
  for i, name in ipairs(p.dep_names) do values[i] = run.values[name] end
  local key = run.scope .. "\0" .. context .. "\0" .. p.src .. "\0" .. concat(values, "\0")
  local hit = run.staged[key] or cache[key]
  local before = bbox()
  if hit then
    node.write(node.copy_list(hit.nodes))
    include(before, hit.bbox)
    run.hits = run.hits + 1
    return true, false
  end
  if run.entries >= MAX_ENTRIES or run.size >= MAX_NODES then return false, false end
  set_bbox(EMPTY)
  run.active = {ptr = ptr, level = tex.currentgrouplevel, tail = top.tail, before = before, key = key}
  run.misses = run.misses + 1
  return false, true
end

function M.finish(run)
  local p = run and run.active
  if not p then return end
  run.active = nil
  local bounds = bbox()
  include(p.before, bounds)
  if p.ptr ~= tex.nest.ptr or p.level ~= tex.currentgrouplevel then return end
  local head = p.tail.next
  local count = head and drawable(head, 0, math.min(MAX_PATH_NODES, MAX_NODES - run.size))
  if count then
    run.staged[p.key] = {nodes = node.copy_list(head), bbox = bounds, count = count}
    run.size = run.size + count
    run.entries = run.entries + 1
  end
end

function M.publish(run, ok)
  if not run then return end
  for key, entry in pairs(run.staged) do
    if ok then
      cache[key] = entry
      order[#order + 1] = key
      total = total + entry.count
    else
      node.flush_list(entry.nodes)
    end
  end
  while #order > MAX_ENTRIES or total > MAX_NODES do
    local key = table.remove(order, 1)
    local e = cache[key]
    total = total - e.count
    node.flush_list(e.nodes)
    cache[key] = nil
  end
end

return M
