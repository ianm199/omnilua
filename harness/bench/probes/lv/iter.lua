local sum, values = 0, {}
for i = 1, 256 do values[i] = i & 15 end
local function it(t, i) i = i + 1; local v = t[i]; if v then return i, v end end
for _ = 1, 120000 do for _, v in it, values, 0 do sum = sum + v end end
print(sum)
