local sum, values = 0, {}
for i = 1, 256 do values[i] = i & 15 end
for _ = 1, 120000 do for _, v in ipairs(values) do sum = sum + v end end
print(sum)
