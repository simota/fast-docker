# 保留した最適化案の再現手順

本番の最適化案はすべて保留・撤回し、最終コードには13回帰テストと測定資産を残しました。この手順は、最終 commit を元に実験用 worktree へ保留パッチを適用し、同じ機械・設定・fixture で不採用案を再評価するためのものです。性能の実測値は記載しません。再構成する案は `lookup`／`lookup_checked` の借用探索と image labels の借用で、両版の追加13テストを揃えます。

統合状態の重要指標に悪化側の CI が残り、指定された安全条件を満たせなかったことが保留理由です。原因は特定できず、すべての区間を真の回帰と断定したものでもありません。過去の一部ケースで悪化側の CI がなかったことを、全指標の非劣化や採用確定へ読み替えないでください。

## 1. 環境と入力を固定する

Linux の同一ホストを使用します。API とログの計測は `/proc`、Unix socketpair、継承 file descriptor を使用し、ログ wrapper は Linux を必須とします。Rust/Cargo、Python、C compiler・linker は証拠 manifest と揃え、両版で同じものを使用してください。Python の測定スクリプトは標準ライブラリを使います。ビルドは [Cargo.lock](../../Cargo.lock)、[Cargo.toml](../../Cargo.toml)、[build.rs](../../build.rs)、[既存の Cargo 設定](../../.cargo/config.toml) を保持します。

以下の環境変数を事前に設定します。測定記録の古い scratch 絶対パスは使用しません。

- `FDOCK_CANDIDATE_REV`：`f11f443fb2a41d88fefc762890259b30f4eb215e`。13テストと計測資産を含む固定 commit で、本番最適化は含みません。
- `FDOCK_REGRESSION_TEST_PATCH`：証拠 archive の `staging/regression-tests-76686ed.patch` の絶対パス。最新 baseline に13件のテストだけを追加します。旧基点向け patch を代用しません。
- `FDOCK_HELD_PRODUCTION_PATCH`：同 archive の `staging/held-traversal-and-labels-production.patch` の絶対パス。実験用 candidate worktree にだけ適用する、保留した本番差分です。
- `FDOCK_LOG_WRAPPER`：同じ archive 内の `staging/recheck_logs_integration.py` の絶対パス。

リポジトリの checkout 内から、Bash で作業用 worktree を作成します。baseline は測定基点の commit に固定し、移動する `main` 名に置き換えません。

```bash
set -euo pipefail
FDOCK_CANDIDATE_REV=f11f443fb2a41d88fefc762890259b30f4eb215e
: "${FDOCK_CANDIDATE_REV:?candidate commit ID を設定してください}"
: "${FDOCK_REGRESSION_TEST_PATCH:?13 tests-only patch の絶対パスを設定してください}"
: "${FDOCK_HELD_PRODUCTION_PATCH:?保留した本番 patch の絶対パスを設定してください}"
: "${FDOCK_LOG_WRAPPER:?logs wrapper の絶対パスを設定してください}"

FDOCK_REPRO_REPO=$(git rev-parse --show-toplevel)
FDOCK_BASELINE_REV=76686ed744370aff464341a3d2e2c95eb7fb4d59
FDOCK_REPRO_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/fdock-reproduce.XXXXXX")
export FDOCK_REPRO_ROOT
mkdir -p "$FDOCK_REPRO_ROOT/results" "$FDOCK_REPRO_ROOT/bin" "$FDOCK_REPRO_ROOT/tmp"

git -C "$FDOCK_REPRO_REPO" worktree add --detach "$FDOCK_REPRO_ROOT/baseline" "$FDOCK_BASELINE_REV"
git -C "$FDOCK_REPRO_REPO" worktree add --detach "$FDOCK_REPRO_ROOT/candidate" "$FDOCK_CANDIDATE_REV"
git -C "$FDOCK_REPRO_ROOT/baseline" apply --check "$FDOCK_REGRESSION_TEST_PATCH"
git -C "$FDOCK_REPRO_ROOT/baseline" apply "$FDOCK_REGRESSION_TEST_PATCH"
git -C "$FDOCK_REPRO_ROOT/baseline" diff --check
git -C "$FDOCK_REPRO_ROOT/candidate" apply --check "$FDOCK_HELD_PRODUCTION_PATCH"
git -C "$FDOCK_REPRO_ROOT/candidate" apply "$FDOCK_HELD_PRODUCTION_PATCH"
git -C "$FDOCK_REPRO_ROOT/candidate" diff --check

rustc --version --verbose > "$FDOCK_REPRO_ROOT/results/rustc-version.txt"
cargo --version > "$FDOCK_REPRO_ROOT/results/cargo-version.txt"
python3 --version > "$FDOCK_REPRO_ROOT/results/python-version.txt"
uname -a > "$FDOCK_REPRO_ROOT/results/uname.txt"
```

baseline の production code は変更せず、candidate が持つ format 4件・filters 2件・VM 7件と同じテストを追加します。candidate へテスト patch を二重適用しません。両 patch の SHA は証拠 manifest と照合し、13テスト patch と本番 patch を取り違えないでください。異なる test binary の構成で比較すると、コード配置・常駐ページ等が交絡します。上流 PR #4 の container index、CLI、inspect は両版に含めます。

最終納品状態そのものの QA を再確認する場合は、上記 candidate への本番 patch 適用を行わずに次の品質確認だけを実行します。その状態の実行ファイルを、以下で評価する「保留案」の実行ファイルと区別して保存してください。

## 2. 品質確認と release artifact の取得

ビルド・テスト・測定を同時に実行せず、順に行います。以降の比較例は、candidate へ保留した本番 patch を適用した実験状態を対象とします。各 worktree に独立した target directory を使い、Cargo の JSONL に stderr を混ぜず、artifact のパスを特定できる状態で保持します。

```bash
for FDOCK_SIDE in baseline candidate; do
  (
    cd "$FDOCK_REPRO_ROOT/$FDOCK_SIDE"
    export CARGO_TARGET_DIR="$FDOCK_REPRO_ROOT/target-$FDOCK_SIDE"
    export CARGO_BUILD_JOBS=2
    export TMPDIR="$FDOCK_REPRO_ROOT/tmp"
    cargo check --locked --all-targets > "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-check.log" 2>&1
    cargo clippy --locked --all-targets -- -D warnings > "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-clippy.log" 2>&1
    cargo test --locked > "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-test-debug.log" 2>&1
    cargo test --locked --release > "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-test-release.log" 2>&1
    cargo test --locked --release --no-run --message-format=json \
      > "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-test-artifacts.jsonl" \
      2> "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-test-build.log"
    cargo build --locked --release --message-format=json \
      > "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-release-artifacts.jsonl" \
      2> "$FDOCK_REPRO_ROOT/results/$FDOCK_SIDE-release-build.log"
  )
done
```

`cargo fmt --all -- --check` の結果も両 worktree で別途保存します。baseline には既存の広範な整形差分があり、失敗を通過扱いにしません。ビルド cache や再コンパイル範囲を揃えた build benchmark ではないため、上記コマンドの所要時間から build 性能の改善は判断しません。

API・ログ用の binary は、次のように Cargo の `profile.test=true` artifact から取り出します。ファイル名の推測や、更新日時が新しい実行ファイルの選択は行いません。

```bash
python3 - "$FDOCK_REPRO_ROOT" <<'PY'
import hashlib
import json
from pathlib import Path
import shutil
import sys

root = Path(sys.argv[1])
identities = {}
for side in ("baseline", "candidate"):
    records = [json.loads(line) for line in (root / "results" / f"{side}-test-artifacts.jsonl").read_text().splitlines() if line.strip()]
    paths = {row["executable"] for row in records if row.get("reason") == "compiler-artifact"
             and row.get("target", {}).get("name") == "fdock"
             and row.get("profile", {}).get("test") is True and row.get("executable")}
    if len(paths) != 1:
        raise SystemExit(f"{side}: expected exactly one fdock test artifact, got {paths}")
    source = Path(paths.pop())
    target = root / "bin" / f"{side}-tests"
    shutil.copy2(source, target)
    original = hashlib.sha256(source.read_bytes()).hexdigest()
    copied = hashlib.sha256(target.read_bytes()).hexdigest()
    if original != copied:
        raise SystemExit(f"{side}: copied artifact digest mismatch")
    identities[side] = {"source_artifact": str(source), "path": str(target),
                        "sha256": copied, "bytes": target.stat().st_size}
(root / "results" / "test-binary-identities.json").write_text(json.dumps(identities, indent=2) + "\n")
PY
```

## 3. 同じ release 依存ライブラリから component driver を4本作る

[build_component_bench.py](../../scripts/build_component_bench.py) は candidate 側の同一 [bench_components.rs](../../scripts/bench_components.rs) を使い、`--source` の `format.rs`・`vmproto.rs` を取り込みます。両版へ **同じ baseline の production artifact JSONL** を渡すことで、`anyhow`・`serde`・`serde_json`・`libc` の release rlib を揃えます。artifact に記録された target directory は削除しないでください。

```bash
FDOCK_SCRIPTS="$FDOCK_REPRO_ROOT/candidate/scripts"
for FDOCK_SIDE in baseline candidate; do
  python3 "$FDOCK_SCRIPTS/build_component_bench.py" \
    --source "$FDOCK_REPRO_ROOT/$FDOCK_SIDE" \
    --artifacts "$FDOCK_REPRO_ROOT/results/baseline-release-artifacts.jsonl" \
    --output-prefix "$FDOCK_REPRO_ROOT/bin/$FDOCK_SIDE-components"
done
```

`baseline-components-timing`、`baseline-components-alloc`、`candidate-components-timing`、`candidate-components-alloc` と、各 prefix の `-build.json` が生成されます。builder は `opt-level=3`、fat LTO、`codegen-units=1`、`panic=abort` などの flags を明示し、alloc 版にだけ `--cfg bench_alloc` を付けます。必要な場合は同じ toolchain のコンパイラを `--rustc /absolute/path/to/rustc` で明示します。生成 manifest に source・rlib・driver・binary の SHA と compiler を残します。

## 4. 全18 component 条件と4条件の追加追試

各コマンドは単独で完了させてから次へ進みます。両版で同じ iteration 数を使い、fresh copy の準備は子 driver の計時・allocator 計測区間外です。

```bash
FDOCK_COMPONENT_ARGS=(
  --baseline "$FDOCK_REPRO_ROOT/bin/baseline-components-timing"
  --candidate "$FDOCK_REPRO_ROOT/bin/candidate-components-timing"
  --baseline-alloc "$FDOCK_REPRO_ROOT/bin/baseline-components-alloc"
  --candidate-alloc "$FDOCK_REPRO_ROOT/bin/candidate-components-alloc"
  --baseline-source "$FDOCK_REPRO_ROOT/baseline"
  --candidate-source "$FDOCK_REPRO_ROOT/candidate"
  --fresh-executable --tmpdir "$FDOCK_REPRO_ROOT/tmp" --target-ms 50
)
python3 "$FDOCK_SCRIPTS/bench_components.py" "${FDOCK_COMPONENT_ARGS[@]}" \
  --trials 60 --output "$FDOCK_REPRO_ROOT/results/components-all-60.json"
python3 "$FDOCK_SCRIPTS/bench_components.py" "${FDOCK_COMPONENT_ARGS[@]}" \
  --trials 120 --cases format_typical,format_root_control,vm_resize,vm_1048576 \
  --output "$FDOCK_REPRO_ROOT/results/components-controls-120.json"
```

`--cases` 省略時は現在の全18ケースです。format は小・通常・大・深い JSON、変数、strict、missing、object、root control を含み、VM は本文サイズと resize／signal／exit／eof を含みます。fixture、template parse、独立した期待値との preflight、各 driver の2回の warmup は計時外です。baseline の3回の pilot で共通 iteration 数を決め、AB／BA 順で比較します。allocator は各側3回・1 operation を別フェーズで計測し、その時間を通常版の時間へ混ぜません。

`--cpu` を省略すると runner は許可 CPU の最小番号へ自分と子を固定し、最後に affinity を戻します。固定する CPU を明示する場合も両版で揃えます。これは他のホスト workload からの隔離ではありません。プロセスの RSS/HWM には fixture・preflight・warmup・mapping が含まれ、計測区間の要求 live heap とは異なります。

## 5. Services／images の API matrix

API runner は release test executable 内の既存 ignored server を起動します。独立した fixture と oracle を使い、正確性確認を省略しない設定です。次の各コマンドは8ラウンド、C=1・4、baseline のみで校正した共通 request 数を用い、目標150 ms・最小10・最大4000 requests/client/trial とします。

```bash
FDOCK_API_ARGS=(
  --baseline "$FDOCK_REPRO_ROOT/bin/baseline-tests"
  --candidate "$FDOCK_REPRO_ROOT/bin/candidate-tests"
  --baseline-revision "$FDOCK_BASELINE_REV+13-regression-tests"
  --candidate-revision "$FDOCK_CANDIDATE_REV+held-traversal-and-labels-production-patch"
  --tmpdir "$FDOCK_REPRO_ROOT/tmp" --fresh-executable
  --sizes small,normal,large --concurrency 1,4 --rounds 8 --warmup 3
  --target-batch-ms 150 --min-requests 10 --max-requests 4000
)
python3 "$FDOCK_SCRIPTS/bench_services.py" "${FDOCK_API_ARGS[@]}" \
  --statuses false,true --output "$FDOCK_REPRO_ROOT/results/services-8.json"
python3 "$FDOCK_SCRIPTS/bench_image_filters.py" "${FDOCK_API_ARGS[@]}" \
  --modes all,match,reject,dangling_control --api-minor 57 \
  --output "$FDOCK_REPRO_ROOT/results/images-8.json"
```

| fixture | small | normal | large |
|---|---|---|---|
| services／tasks／nodes | 1／0／0 | 20／1000／10 | 100／10000／100 |
| images／labels per image | 1／0 | 20／10 | 100／1000 |

API runner は親の CPU affinity を継承し、JSON に記録します。component runner の一時的な pin と混同せず、API の C=1・4 でも同じ許可 CPU・quota を使用してください。各ラウンドは ABBA／BAAB で、4実行分のコピーをラウンド終了まで保持します。コピー・hash・fsync は測定対象の request 処理外です。

各 client の3回の warmup と、その後の completion ping は request latency の測定から除きます。測定 batch 後にも同じ接続へ ping を送り、直前の route cleanup 完了後の RSS/HWM・CPU・I/O を別に残します。request latency と、oracle 確認を含む validated batch throughput、completion ping を含む process counter は測定範囲が違います。warm な fixture の測定であり、cold storage 性能を示すものではありません。

## 6. 変更していないログ経路の統合 control

証拠 archive の wrapper は candidate 側の既存 `bench_logs.py`・`bench_log_writer.py` と共通 helper を読み込みます。wrapper は常に独立した実行ファイルコピーを準備し、以下の4ラウンドを実行します。

```bash
python3 "$FDOCK_LOG_WRAPPER" \
  --repo "$FDOCK_REPRO_ROOT/candidate" \
  --baseline "$FDOCK_REPRO_ROOT/bin/baseline-tests" \
  --candidate "$FDOCK_REPRO_ROOT/bin/candidate-tests" \
  --tmpdir "$FDOCK_REPRO_ROOT/tmp" --rounds 4 \
  --output "$FDOCK_REPRO_ROOT/results/logs-integration-4.json"
```

reader は1万・50万行、tail=100／all、C=1／4 の8条件、writer は10万行、max-size=0／65536、max-file=3 の2条件です。reader は warm file cache・readiness ping を使い、追加の log-request warmup は行いません。writer は保存対象になった全行・順序・payload と rotation の規則を検証します。既存 helper の計測範囲を維持するため、API matrix と同じ completion barrier が追加されたと解釈しません。

reader の wave 内応答は独立標本ではありません。4ラウンドの CI は探索的で、少数の応答から得た pooled P95/P99 は参考値です。writer の `wait4` peak RSS と、driver 自身の post-exec HWM/RSS も区別します。

## 7. 記録と判定

各 raw JSON、Cargo JSONL、ログ、binary/source/fixture/harness の識別情報を、候補 commit と対応付けて保持します。未完了・中断・エラーの結果を成功した report と統合せず、別の記録として残します。`complete=true`／`status=completed`、正確性チェック、終了コード、fixture integrity、cleanup、case 数と実行条件を確認してから数値を解釈してください。

証拠 archive を再作成する場合は、明示的なファイル一覧と `staging/evidence-classifications.txt` の全 `PATH=CLASS` 行を使います。`staging/build_evidence_archive.py` を使用する際は、各行を独立した `--classify "PATH=CLASS"` 引数として渡し、ファイル名 prefix による既定分類へ任せません。`latest` は最新候補に関する記録という分類であり、完了・採用・非劣化を意味しません。builder と分類表は配布する証拠 archive 側の資産です。

component の P50/P95/P99 は繰り返した **batch 平均 operation cost の分布**です。API の個別 request 分布やログの wave／応答分布と同じ指標ではありません。paired CI の単位は component ではペア、API・ログではラウンドで、request 全件を独立な反復として数えません。CI が差分0、比率1を跨ぐことは、改善が確定しないという範囲の情報であり、同等性・非劣性の証明ではありません。複数ケース・指標の探索である点も維持します。

平均・tail・CPU・RSS・HWM・allocation・I/O を併せて確認し、別の重要指標の悪化を改善指標で相殺しません。測定粒度以下の CPU、欠損 counter、baseline が0の比率など、判断できない値は未検証として残します。必要な再測定では条件と比較回数を揃え、都合のよい回だけを最終結果へ選びません。

API／ログ driver は production router や I/O 処理を通しますが、通常の `main`・rootless 初期化・CLI parsing を通る実行経路ではありません。namespace、mount、cgroup、実 container create/run/rm、実ネットワーク、multi-node Swarm、macOS VM の E2E を代替しません。既存の `newuidmap` 不在による CLI 起動失敗も、socketpair の成功から解消済みとは判断しません。
