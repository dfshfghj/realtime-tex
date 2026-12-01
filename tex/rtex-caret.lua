-- The source probe is an ordinary, single TeX character token. Once TeX has
-- scanned its arguments, give the probe an empty glyph with zero dimensions.
local M = {}
local character = 0xF0000
local slot = 0x1FFFFE  -- LuaTeX font slot outside the Unicode code point range
local attribute
local installed = {}
local fields = {
  noad = {"nucleus", "sub", "sup"},
  accent = {"nucleus", "sub", "sup"},
  radical = {"nucleus", "sub", "sup", "degree"},
  fraction = {"num", "denom"},
  choice = {"display", "text", "script", "scriptscript"},
  sub_mlist = {"list"},
}

local function prepare_family(family)
  -- A nested fraction or script can pick a smaller font than the active style.
  for size = 0, 2 do
    local id = node.family_font(family, size)
    if id > 0 then
      if installed[id] == nil then
        local chars = font.getfont(id).characters
        installed[id] = chars[slot] == nil
        if installed[id] then
          font.addcharacters(id, {characters = {[slot] = {width = 0, height = 0, depth = 0}}})
        end
      end
      if not installed[id] then return false end
    end
  end
  return true
end

local function mark(head)
  if not head then return end
  for n in node.traverse(head) do
    local kind = node.type(node.getid(n))
    if (kind == "math_char" or kind == "math_text_char") and n.char == character then
      if prepare_family(n.fam) then
        n.char = slot
        node.set_attribute(n, attribute, 1)
      end
    elseif fields[kind] then
      for _, field in ipairs(fields[kind]) do mark(n[field]) end
    end
  end
end

function M.install(active)
  if not attribute then
    attribute = luatexbase.new_attribute("rtex.caret")
    luatexbase.add_to_callback("pre_mlist_to_hlist_filter", function(head)
      if active() then mark(head) end
      return head
    end, "rtex.caret")
  end
  return attribute
end

function M.setup()
  tex.setmathcode(character, {0, 0, character})
end

return M
