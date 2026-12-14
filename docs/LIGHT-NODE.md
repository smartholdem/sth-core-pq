# Light node (`storage.light`, since 0.29.0) - for relay and delegate

The mode is optional and **disabled by default**. Without it, the node works as before: it stores full history.

## Enabling

```yaml
storage:
  light: true                # default is false
  light_keep_blocks: 1000000 # how many latest blocks to keep (~3 months), minimum 10,000
```

The mode does not depend on forging. With `delegate.enabled: false` you get a light relay, with `true` - a light delegate.  
In 0.29.0, `delegate.light` and `delegate.light_keep_blocks` still work as deprecated aliases: on startup the node prints a warning.  
If old and new keys are set with different values, the node will not start.

`cold_blocks.enabled: true` and `history.enabled: true` are required (these are default values). Otherwise, the node will not start and will return a clear error.

## What happens

- A background archiver deletes blocks older than the retention window together with their transaction index, in steps of at least 50,000 blocks.  
  Mainnet size: about 1.5 GB -> 150–200 MB.
- State (balances, votes, tokens, smartObject), consensus, forging, and rollback (1,000 blocks) do not change: they do not need old blocks.
- Deletion is safe on power loss. The remaining part is copied into new files (`blocks-<n>.zst`, `txs-<n>.dat`), verified and flushed to disk, then a single manifest write switches the node to them, and only after that old files are removed.

## What changes externally

- API: old blocks and transactions return 404 or an empty list. Wallet histories are available only within the stored window.
- P2P: a block request below the pruning boundary gets an empty response, and the peer downloads them from a full node. There are no chain gaps.
- `audit-all`, `audit-wallet`, `snapshot dump` refuse to run on a light node: they require the full chain.
- `/api/node/status` -> `nodeType: "light" | "full"` and `light { enabled, keepBlocks, prunedBelow, prunedTxs }`.
  This data is also visible on the `/status` page.

## Important

Pruning is **irreversible**. If you disable `light`, the node keeps running with what it already has and stops deleting further data, but its type remains `light`.  
To become a full node again, a fresh sync from zero is required.  
Full nodes must remain in the network: new nodes can sync from scratch only from them.

## Full and light node map (0.29.1)

- A light node reports itself to peers. In iroh `GetStatus`, it returns `light` and `prunedBelow`; in legacy `getStatus`, it adds the plugin marker `@smartholdem/core-light`. Full nodes respond in the old format.
- In `/api/node/peers`, each peer has `nodeType` (`full` / `light`) and `prunedBelow`, and `meta` includes `fullPeers` and `lightPeers`. The `/status` page has a “type” column for this.
- During catch-up sync, light peers are used only for blocks they still have, and always after full peers. Therefore, a new node syncing from scratch downloads history only from full nodes.
