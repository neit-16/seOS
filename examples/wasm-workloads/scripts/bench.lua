-- Lua at work: tables, strings, sorting, closures, errors caught with pcall (which
-- on WebAssembly needs exceptions: setjmp/longjmp); prints what it computed.
local text = assert(io.open(arg[1], "rb")):read("a")
local counts, n = {}, 0
for w in text:gmatch("%l%l%l%l+") do
  counts[w] = (counts[w] or 0) + 1
  n = n + 1
end
local list = {}
for w, c in pairs(counts) do list[#list + 1] = {w, c} end
table.sort(list, function(a, b) if a[2] ~= b[2] then return a[2] > b[2] end return a[1] < b[1] end)
print("lua", _VERSION, "words", n, "distinct", #list)
print("top", list[1][1], list[1][2], list[2][1], list[2][2], list[3][1], list[3][2])
local t = {}
for i = 1, 300000 do t[i] = (i * 7919) % 1000003 end
table.sort(t)
local sum = 0
for i = 1, #t, 1000 do sum = sum + t[i] end
print("sort", #t, t[1], t[#t], sum)
local caught = 0
for i = 1, 10000 do
  local ok = pcall(function() if i % 3 == 0 then error("bad " .. i) end return i end)
  if not ok then caught = caught + 1 end
end
print("pcall", caught)
local fib = {}
local function f(k) if k < 2 then return k end if fib[k] then return fib[k] end local v = f(k - 1) + f(k - 2) fib[k] = v return v end
print("fib", f(80), string.format("%.6f", math.sin(1) + math.sqrt(2)))
