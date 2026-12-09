# リポジトリ全体の最適化：最終調査・実装・品質記録

**今回は、本番コードの高速化を採用していません。** 複数の改善を実装して正確性と性能を検証しましたが、統合状態の重要指標に悪化側の信頼区間が残り、指定された安全条件を満たせませんでした。本番の変更はすべて撤回し、13件の回帰テスト、再現可能な計測スクリプト、調査・判断記録を残しました。

以下で示す候補の局所的な改善値は、撤回した案の評価結果です。最終コードの高速化成果として扱いません。採否と patch の識別情報は `staging/final-adoption-decision.json`、検討した最後の統合候補の要約は [候補測定の要約](results/repository-efficiency-candidates.json) に保存しています。


測定日：2026年12月9日。比較基準は `76686ed744370aff464341a3d2e2c95eb7fb4d59`、テスト・計測コードの commit は `f11f443fb2a41d88fefc762890259b30f4eb215e`。

- [保留案の再現手順](repository-efficiency-reproduction.md)
- [全条件の候補測定要約](results/repository-efficiency-candidates.json)
- [証拠アーカイブの識別情報・検証記録](results/repository-efficiency-evidence.json)

`validation/`・`staging/` で始まる証拠パスは、別添 `fast-docker-performance-evidence-2026-12-09.tar.gz` 内の相対パスである。アーカイブは改善・悪化・中断・測定方法の修正前の履歴も保持し、最終コードへ適用していない候補と区別する。

## A. 最適化サマリー

### 調査の起点と比較基点

- 対象は `simota/fast-docker`。開始 commit は `b75d2aeabb9f7604af31f66ded30cbe4a525236a`、tree は `5cbdecc9fd5f352022adee5f352b48e9e6532c1d`。
- 開始時に全141ファイルの内容・Git blob を照合し、開始 tree と一致する clean checkout を確認した。既存の未コミット変更はなかった。
- 作業中に main が `76686ed744370aff464341a3d2e2c95eb7fb4d59` へ進んだため、上流 PR #4 の18ファイルを取り込み、比較基点を更新した。
- 上流の container index、CLI の遅延構築、inspect の画像ロード再利用、`proptest` と lockfile の更新を保持した。[上流の性能記録](container-lookup.md) と、開始時からある [ログ改善記録](log-history.md) は今回の成果に加えていない。
- 最新 main の baseline と candidate に同じ13回帰テストを持たせ、release test executable の構成を揃えて比較した。旧基点の結果は履歴として保持し、最新基点の結果へ読み替えていない。
- 最終状態では `src/format.rs`・`src/filters.rs`・`src/vmproto.rs` が「最新 main + 同じ13テスト」の baseline-source と一致する。`src/swarm.rs` に差分はなく、本番処理の変更は残していない。

### プロジェクト構成と調査範囲

| 領域 | 実際の構成・主なソース |
|---|---|
| アプリケーション | Rust 2021 の単一実行ファイル `fdock`。[Cargo.toml](../../Cargo.toml)、[main.rs](../../src/main.rs) |
| Linux 実行基盤 | namespace、cgroup v2、mount、capability、seccomp、rootless、コンテナ別 shim。[runtime.rs](../../src/runtime.rs)、[security.rs](../../src/security.rs)、[rootless.rs](../../src/rootless.rs)、[shim.rs](../../src/shim.rs) |
| CLI・API | clap の CLI、独自の Docker Engine API router、JSON、Unix socket、Compose の socketpair 経路。[cli.rs](../../src/cli.rs)、[api.rs](../../src/api.rs)、[compose.rs](../../src/compose.rs) |
| イメージ・ビルド | ファイル上の blob・metadata・repository map、registry 通信、tar/gzip/zstd、Dockerfile builder、BuildKit 接続。[image.rs](../../src/image.rs)、[registry.rs](../../src/registry.rs)、[build.rs](../../src/build.rs)、[buildkit.rs](../../src/buildkit.rs) |
| Protocol・表示 | HTTP/2、HPACK、protobuf、JSON から template 形式への表示。[h2.rs](../../src/h2.rs)、[hpack.rs](../../src/hpack.rs)、[proto.rs](../../src/proto.rs)、[format.rs](../../src/format.rs) |
| Swarm・ネットワーク | JSON の状態ファイル、scheduler、RPC、CA、overlay・ingress、DNS。[swarm.rs](../../src/swarm.rs)、[swarm_rpc.rs](../../src/swarm_rpc.rs)、[network.rs](../../src/network.rs)、[dns.rs](../../src/dns.rs) |
| macOS・VM | Virtualization.framework、VM guest、vsock、共有 frame protocol。[machine.rs](../../src/machine.rs)、[vmguest.rs](../../src/vmguest.rs)、[vmproto.rs](../../src/vmproto.rs) |

SQL データベース・ORM とブラウザー UI はなく、SQL query/index、DOM、再レンダリング、JavaScript bundle は対象外だった。[frontend.rs](../../src/frontend.rs) は Dockerfile の解析・lint・subrequest を扱うモジュールである。I/O はファイル、socket、外部プロセスを中心とし、同期処理と明示的な thread を組み合わせている。

主に、起動から runtime/shim への経路、image 一覧、Swarm service 一覧、template 表示、registry・archive・ログの I/O、VM frame の送受信を調べた。重複計算・複製、一覧・検索の計算量、未使用の読込、保持メモリ、エラー処理、更新順序と状態整合性を確認した。

[CI](../../.github/workflows/ci.yml)、[ビルドスクリプト](../../build.rs)、[開発用コンテナ](../../scripts/Dockerfile.dev)、既存 E2E・互換性テスト・benchmark も確認した。生成済みの [HPACK 定数表](../../src/hpack_tables.rs) は変更せず、今回の作業に伴う依存追加、release flags の変更、cache・並列度の変更も残していない。

### 測定環境と比較方法

| 項目 | 条件 |
|---|---|
| 実行環境 | Linux x86_64、AMD EPYC 9V74。専有ホストではなく、他の負荷を完全には排除できない。 |
| ビルド | Rust/Cargo 1.100.1、lockfile固定。既存のrelease設定を両版で共通に使用。 |
| クライアント・集計 | Python 3.12.16、標準ライブラリ。CPU使用率ではなく、プロセスCPU時間を測定。 |
| Component | 実際のformat/VMソースを使用。18条件×60ペア、追加4条件×120ペア。CPU affinityを固定。計時とallocator計装は別binary。 |
| API | service 12条件、image 24条件、各8ラウンド。1/4 client、各clientのwarmup3回を除外。小規模・通常・大規模を比較。 |
| ログ | reader 8条件、writer 2条件、各4ラウンド。正しい全出力・保存行・ローテーションを検証。 |
| 実行順 | 前後をAB/BAまたはABBA/BAABで交互に実行。APIは各ラウンドで4つの独立した実行ファイルコピーを保持。 |
| 統計 | 5,000回のpaired bootstrap。再標本化単位はペア/ラウンドであり、個々のrequestを独立な試行として水増ししない。多重比較補正は行っていない。 |

CPU、メモリ、通信・I/Oの集計範囲は指標ごとに異なる。詳細はCの表と再現手順に記載する。warmup後の測定と起動・warmupを含むRSS/HWMを区別し、cold storage、通常CLI起動、サーバー最大スループットの結果へ一般化しない。

### 実装・評価した候補と扱い

| 位置・候補 | 問題と効率化の根拠 | 最終の扱いと理由 |
|---|---|---|
| [format.rs](../../src/format.rs)：JSON lookup の借用探索 | 入力・中間部分木の複製を除き、最終値だけ複製する。局所 benchmark で時間・allocation の削減を確認した。 | 本番変更は保留・撤回。広い基点借用から探索だけへ縮小して追試したが、control の RSS/HWM に悪化側の区間が残った。 |
| [filters.rs](../../src/filters.rs)：image labels の借用 | ラベル判定のための map・文字列複製を避ける1行の変更。 | 本番変更は保留・撤回。format と組み合わせた最終候補で API・control の全体ゲートを満たせず、局所の複製削減だけを理由に採用しなかった。 |
| [swarm.rs](../../src/swarm.rs)：status 不要時の読込削減 | status 計算に使わない tasks・nodes の走査・読込・JSON 解析を避ける。 | 本番変更を撤回。案を含む統合状態の小規模・4 client で P50 悪化が追試でも残り、CPU 改善で相殺しなかった。 |
| [vmproto.rs](../../src/vmproto.rs)：frame 中間コピー削減 | 送信 frame の中間 buffer・コピーを削減する。 | 本番変更を撤回。独立した実行ファイルコピーによる再確認でも、大きい本文で実行後 RSS の増加が再現した。 |
| [frontend.rs](../../src/frontend.rs)：警告行の索引 | W 件の警告ごとの全文分割が、B byte の入力に対し `O(WB)`。 | 未実装・実測未実施。警告が少ない場合の利益と、索引を保持する期間・peak memory を併せて確認する必要がある。 |
| [hpack.rs](../../src/hpack.rs)・[util.rs](../../src/util.rs)：name 複製・regex 再利用 | name だけ必要な処理で value も複製する箇所、繰り返す regex compile を確認した。 | 未実装・実測未実施。実際の header 分布、無効入力、完全一致経路、寿命・保持量を含む検証が必要。 |
| DNS・状態ファイルの cache／並列性 | 再読込や直列処理を減らせる可能性がある。 | 保留。鮮度、失効、上限、timeout、障害時の応答、更新整合性を検証せずに採用しない。 |

format の案は Map lookup 自体を定数時間にする変更ではない。各 Object の BTreeMap lookup は `O(log n)` のままで、削減対象はパス上の JSON 複製量だった。object・array を返す場合の最終値の clone は残り、最後に試した狭い案では `eval_arg` の root／変数の基点 clone も元へ戻していた。現在はこの探索借用も撤回済みである。

### 優先順位・変更範囲・検証コスト

| 優先した候補 | 対象と影響範囲 | 実装/検証コスト | 主な互換性リスクと検証 |
|---|---|---|---|
| 未使用のtask/node読込 | service一覧のファイルI/O・JSON解析。大きいfixtureで支配的だった。 | 実装は小、API/認可/同時実行の検証は中～大。 | statusの有無、manager等の状態、filter、欠損データを独立oracleで確認。small C4のP50を再測定し撤回。 |
| JSON階層探索のclone | CLI表示等で共有するtemplate評価。走査中の部分木複製量を削減。 | 実装は小、意味論・controlの検証は中。 | owned return、NULL、Unicode、strict error、変数・map順序を13テスト中4件とcomponentで検証。 |
| image labelsのclone | image一覧/filterに共有されるpredicate。既存の短絡順は維持。 | 実装は小、実API/allocator挙動の検証は中～大。 | None/空map/多数/Unicode/不正filter、一覧応答を差分比較。統合状態のCPU/RSS/tailの非劣化を確認できず保留。 |
| VM frame中間buffer | VM protocolの書き込み。wireとwrite/flush呼出し契約は維持。 | 実装は小、境界・I/O故障・メモリの検証は中。 | 全frame、部分書込・中断・0書込・write/flush失敗を検証。RSS増加を再確認し撤回。 |

いずれも別指標の改善で悪化を相殺せず、実装規模が小さいことを性能非劣化の根拠にはしなかった。外部registry・DNS cache・並列度変更は、整合性や運用条件を検証する負担とリスクが大きく、本番変更に進めなかった。

### 全体ゲートを満たせなかった判断

個別の効果と、統合状態の非劣化を分けて評価した。最後の format 探索借用＋labels 借用は正確性チェックに通過した一方、services の CPU・tail・RSS、component の root control、images・ログの一部 control に悪化側の区間が残った。小さい入力や変更箇所を通らないケースも除外せず、候補全体の採用を保留した。

`GET /services` は変更した template lookup や ImageFilter の labels 判定を呼ばず、Swarm の本番処理も元へ戻っていた。したがって、観測差をそれらの局所アルゴリズムのコストへ直接帰属できない。リンク・コード配置・常駐ページ・ホストの変動などは可能性であり、原因と確認したものではない。一方、control であることだけを根拠に観測差を無視することもできない。

複数の相関する指標を探索的に比較した CI を、すべて真の回帰の証明とは扱わない。CI が0、比率なら1を跨ぐ結果も、同等性の証明ではない。現段階で指定の非劣化ゲートを満たす証拠が不足しているため、全本番案を戻す判断とした。大規模 service の改善値や format の局所的な高速化は、不採用案の参考値として保持する。

追加の component メモリ診断 `staging/probe_component_memory.py` は準備したが実行していない。単独の memory control を説明しても API・ログを含む全体ゲートは満たせず、根拠を絞らない追加測定はここで止めた。好ましい CI が出るまで再実行を重ねる方法は採らない。残る候補をすべてノイズと判断したわけでも、改善余地が枯渇したと判断したわけでもない。

## B. 最終状態に残した変更

| ファイル | 変更内容・目的 | 互換性への影響と検証範囲 |
|---|---|---|
| [src/format.rs](../../src/format.rs) | 回帰テスト4件を追加。旧 clone 実装との決定的な差分比較、template golden、strict error を検証する。 | 本番処理は 比較基準 `76686ed` を維持。NULL・array・Unicode・root/変数・戻り値の独立性・エラー全文と位置を確認する。 |
| [src/filters.rs](../../src/filters.rs) | image labels の回帰テスト2件を追加。None・空・多数・Unicode・複数条件・既存の条件拒否を比較する。 | 本番 matcher は 比較基準 `76686ed` を維持。判定順・短絡・`label!` の拒否を含む既存契約を記録する。 |
| [src/vmproto.rs](../../src/vmproto.rs) | wire・I/O 回帰テスト7件を追加。 | 本番送受信は 比較基準 `76686ed` を維持。全 frame、部分書込、Interrupted、WriteZero、write/flush error、呼出し粒度を確認する。 |
| [scripts/bench_components.rs](../../scripts/bench_components.rs) | 実ソースを取り込む format／VM driver と独立 oracle、別 binary の allocator instrumentation。 | 本番 binary へ組み込まない。fixture・parse・preflight・warmup と計測を分離し、結果の解放まで計測に含める。 |
| [scripts/bench_components.py](../../scripts/bench_components.py) | 同一条件のペア比較、raw・統計・SHA、任意の fresh executable copy を記録する。 | 計時版と allocation 版を分離。出力・checksum・I/O の照合、cleanup とコピーの識別情報を保持する。 |
| [scripts/build_component_bench.py](../../scripts/build_component_bench.py) | Cargo artifact JSONL の release rlib を共有し、前後の driver を同じ flags でビルドする。 | 新規依存は不要。source・rlib・driver・binary・compiler の識別情報を保存する。 |
| [scripts/bench_services.py](../../scripts/bench_services.py) | 隔離 Swarm fixture、独立 oracle、production HTTP router を通る API 比較と共通 helper。 | 利用者の既存 store を操作しない。client 上限、request 数、warmup、completion ping、CPU・memory・I/O を記録する。 |
| [scripts/bench_image_filters.py](../../scripts/bench_image_filters.py) | config・manifest・metadata の関係を持つ画像 fixture で、実 API の正常・異常応答を比較する。 | API version、ラベル、reference、他 predicate、旧形式・欠損 metadata を oracle と照合する。 |
| [scripts/probe_api_memory.py](../../scripts/probe_api_memory.py) | `/proc/status`・`smaps` を使う API メモリ診断。 | 診断用資産であり、改善や採用を自動判定するものではない。未実行の追加 component probe と区別する。 |
| [README.md](../../README.md) | 調査結果と新しい計測CLIへの案内を追加。 | 既存の起動・E2E・benchmark手順は保持。 |
| [この報告書](repository-efficiency.md)・[再現手順](repository-efficiency-reproduction.md) | 調査範囲、採否、実測、未検証事項、保留案の復元方法を記録。 | 候補の高速化率を最終成果へ読み替えない。 |
| [候補要約](results/repository-efficiency-candidates.json)・[証拠manifest](results/repository-efficiency-evidence.json) | 全条件の集計、測定範囲、元ファイルのSHA、外部アーカイブの識別情報を保持。 | rawを再集計して好ましい値へ置換せず、不利な結果も保持。 |

比較基準に対する Rust source の最終差分は3ファイル・383行のテスト追加で、本番変更を含まない。`src/swarm.rs` は変更ファイルから除外した。テストや測定資産を追加したこと自体を、本番の性能改善として数えていない。

証拠 archive には、最新 main 向けの `staging/regression-tests-76686ed.patch`、最後の本番案だけを保持する `staging/held-traversal-and-labels-production.patch`、両者を含む `staging/traversal-and-labels-candidate.patch` を分けて保存する。対応する baseline への `git apply --check` は成功した。本番案は最終コードへ適用していない。

再現手順、集計抽出器、ログ control wrapper、失敗・中断・撤回結果も保存する。大きい raw request・trial は外部の証拠 archive、repo 側は小さい要約・manifest・手順を主体とする。過去の記録と最終状態を分類し、`latest` という分類だけを採用・成功の意味に使わない。

## C. 撤回候補の性能比較表

**以下はすべて、本番から撤回した候補を測定した値です。最終版の速度向上・最適化成果を示す表ではありません。採用した本番最適化はありません。**

比較対象は、基点 `76686ed744370aff464341a3d2e2c95eb7fb4d59` に同じ13回帰テストを追加した baseline と、`lookup` / `lookup_checked` の借用探索および image labels の借用を含む撤回候補です。最終版は本番変更を取り消しており、下表の候補と同一ではありません。最終版の性能同等性を、この表から主張しません。

数値は [候補測定の要約](results/repository-efficiency-candidates.json) に収録された最終5 report の概要から抽出しました。raw の再計測、再bootstrap、欠測値の推定はしていません。変化率は `(候補 / baseline − 1) × 100`。CI は変化率の95%区間です。component の ratio CI のみ `(ratio − 1) × 100` へ変換しています。値は表示時に丸め、変化率とCIは丸め前の値から得ています。

### 元の report と反復条件

| ID | 元の source file | 条件・反復 |
|---|---|---|
| C60 | `validation/traversal-components.json` | 18条件、各60 pairs。allocator は各側3回・1 operation。 |
| C120 | `validation/traversal-components-confirmation.json` | 追加4条件、各120 pairs。allocator は各側3回・1 operation。 |
| S | `validation/traversal-and-labels-services.json` | services 12条件、各8 ABBA/BAAB rounds。 |
| I | `validation/traversal-and-labels-images.json` | images 24条件、各8 ABBA/BAAB rounds。 |
| L | `validation/traversal-and-labels-logs.json` | ログ10条件、各4 ABBA/BAAB rounds、計160 trials。 |

表は判断に関係する代表条件です。改善側・悪化側・未確定の指標を併記します。全結果は上記 report を参照してください。

### 指標の読み方

- **Component**：wall/CPU は operation あたりの batch 平均です。P95 は繰り返した batch 平均の分布の95パーセンタイルで、個別リクエストの tail latency ではありません。P95 の変化率CIは元 report にないため補完しません。平均のCIはペアを単位とします。
- **API**：平均・P95・P99 は各 trial の request 分布の統計値を role/round で平均した値です。全リクエストをまとめた単一の P95/P99 ではありません。CI は complete ABBA round を単位とします。throughput は oracle 検証を含みます。
- **CPU・メモリ**：API の「ping込みCPU」は route cleanup を完了させる追加pingの仕事を含み、差し引いていません。component の RSS/HWM は起動・fixture・preflight・warmup を含むプロセス値、allocator の peak live は計測区間の要求バイト数です。両者は同じ指標ではありません。
- **判定**：「改善CI」「悪化CI」は当該CIの向きだけを表します。実装への原因帰属や採用可否の確定ではありません。「未確定」は非劣化の証明ではありません。多数のケース・相関する指標を探索しており、多重比較補正はありません。

### 通常の format：`format_typical`

元：C60、`cases[case="format_typical"]`。共通 batch は 5,004 operations。表中の時間・RSS metric は `timing_summary.{role}` 配下のパスです。CI は `paired_ratios_lower_is_better` 配下の対応する指標の `ci95`。allocator の前後値は `allocator_summary.{role}.{metric}.mean`。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| wall 平均 / `wall_ns_per_operation.mean` | µs/op | 9.844737 | 0.094248 | -99.0427% | [-99.0747%, -99.0045%] | 改善CI |
| CPU 平均 / `cpu_ns_per_operation.mean` | µs/op | 9.818825 | 0.094668 | -99.0359% | [-99.0676%, -99.0014%] | 改善CI |
| wall batch 平均の P95 / `wall_ns_per_operation.p95` | µs/op | 10.722928 | 0.120091 | -98.8801% | 未算出（P95のCIなし） | 記述値のみ |
| 割当呼出し / `allocation_calls` | calls/op | 344 | 2 | -99.4186% | 未算出（各側3回） | 計数減少・3回一致 |
| 要求割当量 / `allocated_bytes` | B/op | 22,680 | 16 | -99.9295% | 未算出（各側3回） | 計数減少・3回一致 |
| 要求 live の peak / `peak_live_bytes` | B | 22,664 | 16 | -99.9294% | 未算出（各側3回） | 計数減少・3回一致 |
| RSS 平均 / `rss_kib.mean` | KiB | 1,281.533333 | 1,269.466667 | -0.9416% | [-0.9933%, -0.8898%] | 改善CI |
| HWM 平均 / `hwm_kib.mean` | KiB | 1,281.533333 | 1,269.466667 | -0.9416% | [-0.9933%, -0.8898%] | 改善CI |

allocator の `end_live_bytes` は両側とも3回すべて0 Bでした。allocator 版の時間を通常版の時間比較に混ぜていません。

### 変数を使用する format：`format_vars`

元：C60、`cases[case="format_vars"]`。共通 batch は 1,453 operations。表中の時間・RSS metric は `timing_summary.{role}` 配下のパスです。CI は `paired_ratios_lower_is_better` 配下の対応する指標の `ci95`。allocator の前後値は `allocator_summary.{role}.{metric}.mean`。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| wall 平均 / `wall_ns_per_operation.mean` | µs/op | 33.682039 | 11.047266 | -67.2013% | [-68.5060%, -66.0276%] | 改善CI |
| CPU 平均 / `cpu_ns_per_operation.mean` | µs/op | 33.520566 | 11.048928 | -67.0384% | [-68.3533%, -65.8975%] | 改善CI |
| wall batch 平均の P95 / `wall_ns_per_operation.p95` | µs/op | 46.048572 | 12.130763 | -73.6566% | 未算出（P95のCIなし） | 記述値のみ |
| 割当呼出し / `allocation_calls` | calls/op | 1,034 | 354 | -65.7640% | 未算出（各側3回） | 計数減少・3回一致 |
| 要求割当量 / `allocated_bytes` | B/op | 68,276 | 23,596 | -65.4403% | 未算出（各側3回） | 計数減少・3回一致 |
| 要求 live の peak / `peak_live_bytes` | B | 44,942 | 22,926 | -48.9876% | 未算出（各側3回） | 計数減少・3回一致 |
| RSS 平均 / `rss_kib.mean` | KiB | 1,309.333333 | 1,281.800000 | -2.1029% | [-2.2895%, -1.8910%] | 改善CI |
| HWM 平均 / `hwm_kib.mean` | KiB | 1,309.333333 | 1,281.800000 | -2.1029% | [-2.2949%, -1.9064%] | 改善CI |

allocator の `end_live_bytes` は両側とも3回すべて0 Bでした。allocator 版の時間を通常版の時間比較に混ぜていません。

### 未変更の root control：RSS の未解決差

元：C120、`cases[case="format_root_control"]`。120 pairs、共通 batch は 612,621 operations。`{{.}}` で数値42を表示する対照経路です。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| wall 平均 / `wall_ns_per_operation.mean` | ns/op | 69.598184 | 69.141671 | -0.6559% | [-2.2928%, +1.1620%] | 未確定 |
| CPU 平均 / `cpu_ns_per_operation.mean` | ns/op | 69.312413 | 68.550609 | -1.0991% | [-2.2949%, +0.0700%] | 未確定 |
| RSS 平均 / `rss_kib.mean` | KiB | 1,223.666667 | 1,226.766667 | +0.2533% | [+0.0490%, +0.4853%] | 悪化CI |
| HWM 平均 / `hwm_kib.mean` | KiB | 1,223.666667 | 1,226.766667 | +0.2533% | [+0.0463%, +0.4667%] | 悪化CI |

RSS の平均差は **+3.100000 KiB**。RSS/HWM の前後平均は同じであり、独立した2件の悪化証拠として数えません。allocation は両側とも `allocation_calls=2`、`allocated_bytes=16`、`peak_live_bytes=16`、`end_live_bytes=0`（各3回）。この小さい差も根拠なく除外していません。

### images：大規模 label match、C1（改善と他指標を併記）

元：I、`summary["large/filter=match/clients=1"].paired_metrics`。前後値は各metricの `baseline_mean` / `candidate_mean`、変化率・CIは `delta_percent` / `delta_percent_ci95`。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| request 平均 / `request_mean_latency_ms` | ms/request | 53.153490 | 45.623657 | -14.1662% | [-19.7849%, -7.6104%] | 改善CI |
| trial request P95 の平均 / `request_p95_latency_ms` | ms | 62.461147 | 52.215369 | -16.4034% | [-31.0199%, +3.0823%] | 未確定 |
| trial request P99 の平均 / `request_p99_latency_ms` | ms | 66.740717 | 54.500973 | -18.3392% | [-36.1483%, +6.6023%] | 未確定 |
| 検証込み throughput / `validated_batch_requests_per_second` | requests/s | 18.846114 | 22.048452 | +16.9920% | [+9.7154%, +24.3112%] | 改善CI |
| サーバーCPU・ping込み / `cpu_seconds_including_completion_barrier_per_request` | ms/request | 53.116591 | 45.677770 | -14.0047% | [-19.1787%, -8.1407%] | 改善CI |
| completion後RSS / `rss_after_completion_barrier_bytes` | MiB | 31.687256 | 31.623047 | -0.2026% | [-0.4917%, +0.1652%] | 未確定 |
| completion後HWM / `hwm_after_completion_barrier_bytes` | MiB | 31.687256 | 31.623047 | -0.2026% | [-0.4917%, +0.1652%] | 未確定 |
| minor faults・ping込み / `minflt_including_completion_barrier_per_request` | faults/request | 33.900000 | 33.900000 | +0.0000% | [+0.0000%, +0.0000%] | 未確定 |

100 images・各1000 labels、8 rounds。平均時間・throughput・CPUに改善側CIがある一方、P95/P99とRSS/HWMはCIが0をまたぎます。`rchar_including_completion_barrier_per_request` は両側4,197,090 B/request、`syscr_including_completion_barrier_per_request` は両側700 calls/request。storage の read/write bytes はwarm測定で両側0でした。これをcold I/Oの非劣化証明にはしません。

### images：通常規模 label match、C1（CPU の悪化側CI）

元：I、`summary["normal/filter=match/clients=1"].paired_metrics`。前後値は各metricの `baseline_mean` / `candidate_mean`、変化率・CIは `delta_percent` / `delta_percent_ci95`。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| request 平均 / `request_mean_latency_ms` | ms/request | 0.485821 | 0.528959 | +8.8793% | [-0.0184%, +18.5216%] | 未確定 |
| trial request P95 の平均 / `request_p95_latency_ms` | ms | 0.617522 | 0.719545 | +16.5214% | [-1.8402%, +34.7565%] | 未確定 |
| 検証込み throughput / `validated_batch_requests_per_second` | requests/s | 2,040.378614 | 1,894.453524 | -7.1519% | [-14.6547%, +0.9438%] | 未確定 |
| サーバーCPU・ping込み / `cpu_seconds_including_completion_barrier_per_request` | ms/request | 0.449905 | 0.485927 | +8.0065% | [+0.7442%, +16.0523%] | 悪化CI |
| completion後RSS / `rss_after_completion_barrier_bytes` | MiB | 6.451416 | 6.466064 | +0.2271% | [-0.7614%, +1.1361%] | 未確定 |
| minor faults・ping込み / `minflt_including_completion_barrier_per_request` | faults/request | 0.258621 | 0.264368 | +2.2222% | [+2.2222%, +2.2222%] | 悪化CI |

20 images・各10 labels、8 rounds。minor fault のCI幅0は同じ離散的な測定窓差が繰り返された結果で、プロセス全期間のfaultやdisk I/Oの増加をそのまま意味しません。

### services：small / status=false / C1（変更していない経路）

元：S、`summary["small/status=false/clients=1"].paired_metrics`。前後値は各metricの `baseline_mean` / `candidate_mean`、変化率・CIは `delta_percent` / `delta_percent_ci95`。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| request 平均 / `request_mean_latency_ms` | ms/request | 0.066366 | 0.068137 | +2.6686% | [-3.5667%, +9.8352%] | 未確定 |
| 検証込み throughput / `validated_batch_requests_per_second` | requests/s | 14,810.640191 | 14,450.043371 | -2.4347% | [-9.2279%, +4.6275%] | 未確定 |
| サーバーCPU・request窓 / `cpu_seconds_per_request` | µs/request | 40.358044 | 42.575850 | +5.4953% | [+1.5238%, +11.3348%] | 悪化CI |
| completion後RSS / `rss_after_completion_barrier_bytes` | MiB | 5.801270 | 5.759766 | -0.7154% | [-1.9766%, +0.4069%] | 未確定 |

1 service・0 tasks・0 nodes、8 rounds。ここに記載したCPUはcompletion ping前までの測定窓です。Swarm本番変更は測定時点ですでに撤回済みであり、この差をSwarmの変更効果とは扱いません。

### ログ reader：50万行 / tail=all / C1

元：L、`summary["reader/rows=500000/tail=all/clients=1"].paired_metrics`。前後値は各metricの `baseline_mean` / `candidate_mean`、変化率・CIは `delta_percent` / `delta_percent_ci95`。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| 検証済みログ throughput / `correct_log_records_per_second` | records/s | 633,087.682056 | 604,897.496767 | -4.4528% | [-8.0906%, -1.1210%] | 悪化CI |
| 応答完了の平均 / `response_mean_complete_ms` | ms/response | 802.934509 | 835.755404 | +4.0876% | [-0.9017%, +8.7905%] | 未確定 |
| サーバーCPU / `server_cpu_ms` | ms/trial | 777.500000 | 816.250000 | +4.9839% | [+1.0187%, +9.2622%] | 悪化CI |
| 終了後サーバーRSS / `server_rss_after_bytes` | MiB | 6.319824 | 6.262695 | -0.9040% | [-4.2708%, +2.8266%] | 未確定 |

**4 rounds 限定の探索的比較**です。C1の応答完了平均であり、component のbatch P95やAPIのtrial request P95とは異なります。`server_peak_rss_bytes` の前後値・変化率・CIはこのRSS行と同じです。reader CPUは `/proc/<pid>/stat` のtick単位です。`server_rchar_delta` は両側173,898,984 B/trial、`server_syscr_delta` は両側2,665 calls/trial、storage read/write bytes は両側0でした。

### ログ writer：10万行 / rotationなし

元：L、`summary["writer/rows=100000/max_size=0/max_file=3"].paired_metrics`。前後値は各metricの `baseline_mean` / `candidate_mean`、変化率・CIは `delta_percent` / `delta_percent_ci95`。

| 指標 / 元metric | 単位 | baseline | 撤回候補 | 変化率 | 変化率の95%CI | 評価 |
|---|---|---:|---:|---:|---|---|
| 正しい入力行 throughput / `correct_input_rows_per_second` | rows/s | 757,555.537062 | 707,893.396162 | -6.5556% | [-10.4406%, -1.9647%] | 悪化CI |
| writer処理時間 / `writer_ms` | ms/trial | 130.869664 | 140.665121 | +7.4849% | [+1.3780%, +12.7201%] | 悪化CI |
| 起動等込みwall / `wall_ms` | ms/trial | 134.210272 | 143.536944 | +6.9493% | [+0.5620%, +12.3898%] | 悪化CI |
| user+system CPU / `cpu_ms` | ms/trial | 132.612250 | 140.765875 | +6.1485% | [-0.8682%, +11.5041%] | 未確定 |
| user CPU / `user_cpu_ms` | ms/trial | 73.162500 | 83.677250 | +14.3718% | [+2.8947%, +27.3239%] | 悪化CI |
| writer終了後RSS / `writer_rss_after_bytes` | MiB | 4.300781 | 4.273438 | -0.6358% | [-3.1125%, +1.2163%] | 未確定 |
| wait4 peak RSS / `peak_rss_bytes` | MiB | 21.908203 | 21.908203 | +0.0000% | [+0.0000%, +0.0000%] | 未確定 |

**4 rounds 限定の探索的比較**です。`writer_ms` と `wall_ms` の測定範囲は異なります。`writer_vm_hwm_bytes` は終了後RSS行と同じ前後値・変化率・CIでした。`peak_rss_bytes` はwait4の値でfork/exec前の影響を含み、post-exec HWMと区別します。`writer_write_bytes_delta` は両側19,800,064 B/trial、`writer_syscw_delta` は両側100,000 calls/trial。

### 採否との関係

表の改善値と悪化値を相殺して採用していません。多数の指標の原因切り分けと全体の非劣化を確認できなかったため、本番候補を撤回しました。最終成果として残すのは13回帰テスト、再現可能な計測資産、測定結果と判断の記録です。最終版の新しい速度向上値や、未測定の指標は記入していません。

APIの正確性確認は services が両側49件成功、images が両側29件成功。ログは10条件160 trialsすべて成功。これらの正確性確認を、性能の非劣化確認へ読み替えていません。

## D. 品質保証結果

### 最終の tests-only 状態

本番案を撤回した後の最終 QA を完了し、各結果を確定した。候補を撤回する前の98成功を、最終コードの実行結果として流用していない。既存の fmt 失敗・CLI 起動失敗も以下に含める。

| 項目 | 最終状態の確認 | 証拠・補足 |
|---|---|---|
| debug 単体テスト | 98成功・0失敗・2 ignored | `validation/final-tests-only-test-debug.log`。最終状態で再実行した結果。 |
| release 単体テスト | 98成功・0失敗・2 ignored | `validation/final-tests-only-test-release.log`。最終状態で再実行した結果。 |
| 型チェック | 成功 | 最終状態の `cargo check --locked --all-targets`。 |
| Clippy | 成功 | 最終状態の `cargo clippy --locked --all-targets -- -D warnings`。 |
| 本番 release build | 成功 | 最終 production executable は baseline と byte-identical。 |
| rustfmt | 終了コード1 | baseline と同様、既存の広範な整形差分による。成功扱いにしない。 |
| diff 確認 | `git diff --check` 終了コード0 | source 差分は回帰テスト383行。本番処理の差分はない。 |
| 追加 Python 5スクリプト | AST 構文確認・`--help` 成功 | 性能試験の再実行や、すべての実行分岐の検証を意味するものではない。 |
| production `--help` | 終了コード1 | baseline と同じ `newuidmap` 不在による rootless 初期化失敗。通常の CLI 起動成功とは扱わない。 |

各コマンドの終了コードは `validation/final-tests-only-qa-pipeline.json` と対応する command JSON に保存した。最終 QA の記録が完了したことと、既存失敗を含む全ゲートが通過したことは区別する。

最終 release test executable は **baseline + 同じ13テストと byte-identical** である。SHA-256 は `bc4d2a13ccb76e78547337ecf157c22e3a7a3a5ae19efc3ff36adfd29a54c727`、size は12,813,752 bytes。証拠は `validation/final-tests-only-test-binary.json`。production executable も baseline と byte-identical で、SHA-256 は `c2bfcccde9370256d3dc406075ce0f6bc9263722836ee0e73bf3874d31f1c481`、size は11,773,936 bytes。証拠は `validation/final-tests-only-production-binary.json`。

同一の test executable で実行済みの baseline API 正確性結果を再利用する。最終状態で API 性能測定・正確性試験・E2E を新たに実行し直してはいない。binary の一致を確認して検証を終え、rootless・通常 CLI・実環境 E2E の制約は残す。

| 再利用する baseline の正確性記録 | 成功・失敗 | 証拠と扱い |
|---|---|---|
| `/services` | 49成功・0失敗 | `validation/traversal-and-labels-services.json` の baseline 側。最新 main の同一 test executable。 |
| `/images/json` | 29成功・0失敗 | `validation/traversal-and-labels-images.json` の baseline 側。最新 main の同一 test executable。 |

API の件数は Rust 単体テストへ合算しない。単体テストは各ログの最終集計を用い、子プロセスが出す「1 passed」を重ねて加算しない。2件の ignored は既存の API server・LogWriter 用 benchmark entry で、今回無効化したものではない。上流の container lookup property test の400ケースも unit test 400件として数えない。

### 候補評価時の確認と限界

最後の撤回候補は release 98件、services の12条件、images の24条件、logs の10条件の評価を完了し、記録上の正確性確認に通過していた。しかし、正確性の成功は性能の非劣化を意味しない。これらの候補側性能結果を、最終 tests-only 状態の性能値として扱わない。

最新 main の [GitHub Actions run 48218960721](https://github.com/simota/fast-docker/actions/runs/48218960721) は failure で、`validation/latest-main-ci.json` では `check` と `cli-api-parity` が `runner_id=0`、`steps=[]` だった。原因は特定できず、今回の候補や最終変更が原因とは断定しない。ローカル QA の成功で remote CI 成功とも扱わない。

baseline の rustfmt には [build.rs](../../build.rs)・[api.rs](../../src/api.rs) などの既存差分があり、無関係な全面整形は行っていない。warning・型チェック・テストを抑制して通過扱いにした項目はない。

## E. 未検証の範囲と残存課題

| 項目 | 制約・残存リスク |
|---|---|
| 通常 CLI／rootless 起動 | baseline と候補の production `--help` は `newuidmap` 不在で初期化に失敗した。通常 main 経由の起動時間・CLI 全面互換性は未検証。 |
| 特権・namespace E2E | 実 container create/run/rm、mount、cgroup、実 CLI/API parity は環境制約により確認していない。socketpair driver の成功で代替しない。 |
| macOS・実 VM | 実行記録は Linux x86_64。macOS build、Virtualization.framework、vsock・実 VM E2E は未検証。 |
| 分散・外部サービス | multi-node Swarm、実 registry、実 network 障害、長時間運用は fixture の範囲外。 |
| trace・全体 profile | `PTRACE_TRACEME` が拒否され、strace は取得できなかった。本番相当の全体 profile や、control で観測された差の原因は未解明。 |
| build 性能 | dependency cache・再コンパイル範囲を統一した比較ではない。ビルド成功や本番変更の撤回から、test/CI/build 時間の非劣化は主張しない。 |
| メモリ・I/O | allocator の要求量は管理領域・fragmentation 等を含まず、RSS は mapping・setup 等を含む。warm な fixture の logical I/O と cold storage の負荷を区別する。 |
| 統計・採否 | 多数の相関指標の探索的な CI で、logs は少数ラウンド。すべての悪化側区間を真の回帰と断定せず、非劣化を確認できなかったという判断を保持する。 |
| 未実行の追加診断 | component memory probe は準備のみ。単独の診断で全体ゲートを満たす見通しがなく、追加測定を停止した。 |
| 上流 index の制約 | 旧 writer 混在、削除と古い snapshot 保存の競合、stale entry 蓄積は上流文書に残る。今回解消したとは扱わない。 |

未測定のローカル候補は残る。frontend の行索引、HPACK、regex などは追加 fixture による評価が可能で、残りすべてがノイズや検証不能とは断定しない。全体 profile がないため、改善後のボトルネック移動や改善余地の枯渇も確認していない。

将来再検討する場合は、実運用の入力分布と workload、事前に決めた重要指標、測定分解能・比較単位を揃えて評価する。cache・共有状態・並列化には、失効・容量・cancel・timeout・エラー伝播・整合性の検証が必要である。今回残した回帰テストと測定資産は、その評価を再開するためのものであり、確認できていない性能効果を補うものではない。
