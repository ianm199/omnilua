local f, t, sum = rawlen, {1,2,3}, 0
for _ = 1, 30720000 do sum = sum + f(t) end
print(sum)
