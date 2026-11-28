local sum, k = 0, 1
repeat sum = sum + (k & 1); k = k + 1 until k > 12000000
print(sum)
