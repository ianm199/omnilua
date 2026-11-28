local f, t = function() end, {1,2,3}
for _ = 1, 10000000 do f(t) end
