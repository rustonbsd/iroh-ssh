# BIN=holds the iroh-ssh binary that gets benchmarked
$BIN server --ssh-port 22 >server.log 2>&1 & SERVER_PID=$!
until NODEID=$(grep -oE '[0-9a-f]{64}' server.log | head -1); [ -n "$NODEID" ]; do sleep 0.2; done
head -c 4G /dev/urandom > /dev/shm/blob
ssh -o ProxyCommand="$BIN proxy $NODEID" x 'cat /dev/shm/blob' | dd of=/dev/null bs=1M status=progress
dd if=/dev/shm/blob bs=1M status=progress | ssh -o ProxyCommand="$BIN proxy $NODEID" x 'cat > /dev/null'
kill $SERVER_PID
rm server.log