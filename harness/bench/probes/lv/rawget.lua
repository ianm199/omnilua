local f, t, sum = rawget, {1,2,3}, 0
for _ = 1, 30720000 do sum = sum + f(t, 2) end
print(sum)
