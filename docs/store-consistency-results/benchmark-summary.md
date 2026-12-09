# Container store: release比較の要点

**3runすべてで正しさ・出力互換性・全件監査・candidate破損probe・終了時binary hash照合が成立。exact read-workは未取得のままで、全runのexit2を保持する。** 性能同等性や回帰不存在を証明した扱いにはしない。

| run | N実行順 | seed | 各操作のpairs | CLI timings | raw JSON |
|---|---|---:|---:|---:|---|
| initial | 10 → 10,000 | 1 | 30 | 1,200 | [bench-store-release.json.gz](bench-store-release.json.gz) |
| reverse | 10,000 → 10 | 1 | 30 | 1,200 | [bench-store-release-reverse.json.gz](bench-store-release-reverse.json.gz) |
| seed2_n10 | 10 | 2 | 100 | 2,000 | [bench-store-release-seed2-n10.json.gz](bench-store-release-seed2-n10.json.gz) |

同一release binaries・harnessを使用。warmup3、work samples3、bootstrap2,000。paired実行順はAB/BA交互。全run・全外れ値を保持し、成功閾値は後付けしていない。下表は中央値比と95% CI。CIは名目95%のpercentile bootstrapで、多重比較補正はしていない。

## N増加時の遅延signalと反転追試

比はN=10,000 / N=10。初回の増加はサイズ順反転で再現せず、サイズと経過時点の交絡を切り分ける必要があった。

| 操作・variant | initial N比 [95% CI] | reverse N比 [95% CI] |
|---|---:|---:|
| rename baseline | 1.554 [1.172, 1.748] | 0.996 [0.910, 1.139] |
| rename candidate | 1.609 [1.215, 1.857] | 1.014 [0.904, 1.164] |
| resource update baseline | 1.294 [1.056, 1.406] | 0.914 [0.763, 1.076] |
| resource update candidate | 1.259 [1.104, 1.647] | 1.104 [0.880, 1.329] |

candidateの指定名createは両runでN比が約1.07〜1.08、反転CIは1.004〜1.220。これを捨てず、「全操作でNの影響がゼロ」とは報告しない。全10操作の中央値・全CI・サイズ比は添付summary JSONに保持している。

## N=10・自動名createのsignalと独立seed追試

比はcandidate / baseline、差はcandidate中央値 − baseline中央値（ms）。反転runの単一signalを保持し、独立seed2・100pairsで再現を検証した。

| run | 指定名create比 [95% CI] | 自動名create比 [95% CI] | 自動名create差ms [95% CI] |
|---|---:|---:|---:|
| initial | 0.974 [0.849, 1.135] | 0.994 [0.732, 1.556] | -0.022 [-1.203, 1.950] |
| reverse | 0.934 [0.867, 1.041] | **1.156 [1.030, 1.276]** | **+0.420 [+0.088, +0.718]** |
| seed2_n10 | 0.895 [0.784, 1.122] | 1.015 [0.876, 1.212] | +0.066 [-0.586, +0.873] |

同じsignalは独立seedの追試で再現しなかった。これは回帰不存在や性能同等性の証明ではない。seed2には54/117ms級の外れ値もあり、削除していない。

wait4 CPU（user+system、各3sampleの中央値）はseed2の指定名createがbaseline3.536 / candidate3.793ms、自動名が6.111 / 3.640ms。自動名固有の候補側CPU増加もこの補助標本では再現しない。標本数が少なく、read syscall/open回数の代用にはしない。

## 確認済み／未確認

- 全runで通常fixtureの全件監査と全timed sampleのoracleが成立。candidateは別fixtureの無関係破損時10操作に成功し、全件listing・target破損の8 negative controlsを通常エラーで拒否した。
- baselineでは全件listingの破損黙殺と破損target名reuseを検出。candidateでは拒否される。
- straceと `/proc/PID/io` は環境拒否。exact read-workはinitial40・reverse40・seed2_n10 20の組合せで未確認。既存拒否記録を再利用し、禁止された観測を再試行していない。
- 正確なファイルopen/read/ディレクトリ走査回数、API性能、privileged lifecycle/network/cgroupは今回のCLI測定から推定しない。
- `benchmark-summary.json` に全runのorder/seed/samples、raw JSON SHA256、固定binary/harness hash、checks、全operationの中央値とCI、size比、各createの絶対差とCPU raw補助値を収録した。
