local f, t = rawget, {1,2,3}
for _ = 1, 10000000 do f(t,2) end
