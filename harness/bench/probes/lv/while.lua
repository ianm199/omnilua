local sum, j = 0, 1
while j <= 12000000 do sum = sum + (j & 3); j = j + 1 end
print(sum)
