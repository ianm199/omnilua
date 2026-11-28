local sum, values = 0, {}
for i = 1, 256 do values[i] = i & 15 end
for _ = 1, 120000 do for i = 1, 256 do sum = sum + values[i] end end
print(sum)
