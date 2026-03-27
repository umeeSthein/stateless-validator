# coverage_analyzer 

## result
coverage_analyzer 是一个针对 mega-evm 代码库的 LLVM 覆盖率分析工具，核心逻辑：
1. 读取每个 EVM block 执行时生成的 .profraw 文件
2. 用 llvm-profdata + llvm-cov 提取每个 block 覆盖了 mega-evm 哪些代码行
3. 用贪心集合覆盖算法找到：覆盖所有曾被触达代码的最小 block 子集

---
数据规模

┌─────────────────────────┬───────────────────────────────┐
│          维度           │             数值              │
├─────────────────────────┼───────────────────────────────┤
│ 分析的 block 数量       │ 5,654 个（6441469 ~ 6447122） │
├─────────────────────────┼───────────────────────────────┤
│ mega-evm 总插桩行数     │ 4,601 行                      │
├─────────────────────────┼───────────────────────────────┤
│ 所有 block 并集覆盖行数 │ 2,137 行（占总行数 46.4%）    │
└─────────────────────────┴───────────────────────────────┘

关键发现：即使集合所有 5654 个 block，也只覆盖了 mega-evm 46.4% 的代码行，另外 ~53.6%
从未被触发（错误路径、特殊 hardfork 分支、未被用到的 precompile 等）。

---
核心结果：Set Cover

仅需 5 个 block 即可覆盖所有 5654 个 block 触达的全部代码：

┌──────┬─────────┬──────────────┬────────────┐
│ 步骤  │  Block  │ 新增覆盖行数   │ 累计覆盖率  │
├──────┼─────────┼──────────────┼────────────┤
│ 1    │ 6442520 │ 2126         │ 99.49%     │
├──────┼─────────┼──────────────┼────────────┤
│ 2    │ 6441478 │ 5            │ 99.72%     │
├──────┼─────────┼──────────────┼────────────┤
│ 3    │ 6441469 │ 4            │ 99.91%     │
├──────┼─────────┼──────────────┼────────────┤
│ 4    │ 6441625 │ 1            │ 99.95%     │
├──────┼─────────┼──────────────┼────────────┤
│ 5    │ 6441821 │ 1            │ 100.00%    │
└──────┴─────────┴──────────────┴────────────┘

最惊人的结论：Block 6442520 单独一个就覆盖了 99.49%（2126/2137 行）。其余 4 个 block
合计只补充了 11 行新覆盖。

---
每个 block 的个体覆盖率

所有 5654 个 block 的个体覆盖率极其集中：
- 绝大多数 block：~45.34%（约 2086 行）
- 最高的 block（6442520）：46.21%（2126 行）
- 覆盖率变化幅度极小，约 0.87 个百分点

这说明这批 block 的交易内容非常同质化，执行路径高度重叠。

---
覆盖最多代码的源文件（跨所有 block 的并集）

┌─────────────────────┬──────────┐
│        文件         │ 覆盖行数 │
├─────────────────────┼──────────┤
│ evm/instructions.rs │ 353      │
├─────────────────────┼──────────┤
│ evm/execution.rs    │ 266      │
├─────────────────────┼──────────┤
│ block/executor.rs   │ 229      │
├─────────────────────┼──────────┤
│ evm/host.rs         │ 140      │
├─────────────────────┼──────────┤
│ limit/limit.rs      │ 137      │
├─────────────────────┼──────────┤
│ evm/context.rs      │ 129      │
├─────────────────────┼──────────┤
│ block/limit.rs      │ 95       │
├─────────────────────┼──────────┤
│ limit/data_size.rs  │ 95       │
└─────────────────────┴──────────┘

---
结论

1. 5 个 block 足够：如果要用最少的 block 测试 mega-evm，选 block 6442520, 6441478, 6441469,
6441625, 6441821 即可达到与所有 5654 个 block 等价的代码覆盖率
2. 存在覆盖盲区：mega-evm 约 54% 的代码从未被这批 block 触达，需要构造特殊
block（如合约部署、precompile 调用、异常交易等）才能覆盖
3. block 同质化严重：5654 个 block 覆盖路径几乎完全重叠，从覆盖率角度看大量 block 是冗余的

## command

```sh
LLVM_PROFILE_FILE=/dev/null RUSTFLAGS="-C instrument-coverage" cargo build --release --bin stateless-validator --features coverage

# Run in coverage mode:
LLVM_PROFILE_FILE=/dev/null \
./stateless-validator \
--coverage \
--coverage-dir /home/fft/coverage/coverage_output \
--coverage-manifest /home/fft/coverage/coverage_output/manifest.jsonl \
--data-dir /home/fft/coverage \
--witness-endpoint "https://mainnet.megaeth.com/rpc?vip=1&u=krabat&v=5184000&s=mafia&verify=1770540506-oqRDU%2BGSRxw0YrYEzMFqrqwYBntaZrP8TvE38ILVt%2Fs%3D" \
--genesis-file /home/fft/coverage/genesis.json \
--log.file-directory /home/fft/coverage/logs \
--log.file-filter debug \
--log.stdout-filter info \
--start-block 0x10792711ea5fff182a5facefbcbe0f51b16562e7bb06148ae170df9a3adcb031 \
--rpc-endpoint "https://mainnet.megaeth.com/rpc?vip=1&u=krabat&v=5184000&s=mafia&verify=1770540506-oqRDU%2BGSRxw0YrYEzMFqrqwYBntaZrP8TvE38ILVt%2Fs%3D" \
>/dev/null 2>&1 &

echo $! > stateless-validator.pid


1. 合并 raw profile

# 单个 block
llvm-profdata merge -sparse \
./cov_out/block_7300001_0x479a...0e43.profraw \
-o block_7300001.profdata

# 或合并多个 block 的 profraw
llvm-profdata merge -sparse ./cov_out/*.profraw -o merged.profdata

2. 生成报告 

BINARY=./target/release/stateless-validator

# 总览 — 按文件统计覆盖率
llvm-cov report $BINARY --instr-profile=block_7300001.profdata

# 只看 mega-evm 的覆盖率
llvm-cov report $BINARY --instr-profile=block_7300001.profdata \
--sources-regex='mega-evm'

# 带源码的详细视图 — 每行标注命中次数
llvm-cov show $BINARY --instr-profile=block_7300001.profdata \
--show-branches=count \
--sources-regex='mega-evm'

# 导出为 HTML 方便浏览
llvm-cov show $BINARY --instr-profile=block_7300001.profdata \
--show-branches=count \
--sources-regex='mega-evm' \
--format=html -output-dir=./cov_html

python3 -m coverage_analyzer --profraw-dir /home/fft/coverage/coverage_output --binary /home/fft/coverage/stateless-validator --output-dir /home/fft/coverage/analysis_results --workers 8 --html-report

python3 -m coverage_analyzer --profraw-dir /home/fft/coverage/coverage_output --binary /home/fft/coverage/stateless-validator --output-dir /home/fft/coverage/analysis_results --workers 8 --html-report


python3 -m coverage_analyzer --profraw-dir /home/blockchain/coverage/coverage_output --binary /home/blockchain/coverage/stateless-validator-ff580e8e4d5a35fcf0be53877d3265706658f3e9 --output-dir /home/blockchain/coverage/analysis_results --llvm-profdata /home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --llvm-cov /home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --workers 8 --html-report 

rustup component add llvm-tools-preview --toolchain nightly-2026-02-03 

/home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov export /home/blockchain/coverage/stateless-validator-ff580e8e4d5a35fcf0be53877d3265706658f3e9 --instr-profile=/home/blockchain/coverage/analysis_results/profdata/block_6441476.profdata --sources-regex=mega-evm 2>&1 | head -50

/home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov  export /home/blockchain/coverage/stateless-validator-ff580e8e4d5a35fcf0be53877d3265706658f3e9 --instr-profile=/home/blockchain/coverage/analysis_results/profdata/block_6441476.profdata 2>&1 | head -50


/home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov export --help 2>&1 | grep -i -E 'regex|source|filter'  

/home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov export /home/blockchain/coverage/stateless-validator-ff580e8e4d5a35fcf0be53877d3265706658f3e9 --instr-profile=/home/blockchain/coverage/analysis_results/profdata/block_6441476.profdata --ignore-filename-regex='(?!.*mega-evm)'2>&1 | head -100


/home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov export /home/blockchain/coverage/stateless-validator-ff580e8e4d5a35fcf0be53877d3265706658f3e9 --instr-profile=/home/blockchain/coverage/analysis_results/profdata/block_6441476.profdata 2>&1 | python3 -c "
import sys, json                                                                                              
d = json.load(sys.stdin)                                                                                      
files = d['data'][0]['files']
print(f'Total files: {len(files)}')                                                                           
mega = [f['filename'] for f in files if 'mega-evm' in f['filename']]                                          
print(f'mega-evm files: {len(mega)}')                                                                         
for f in mega[:10]:                                                                                           
    print(f'  {f}')                                                                                           
"  



sudo python3 -m coverage_analyzer merge-covers --set-cover-files /home/blockchain/coverage/min_set/set_cover_blocks.txt --profdata-dirs /home/blockchain/coverage/min_set --binary /home/blockchain/coverage/stateless-validator-ff580e8e4d5a35fcf0be53877d3265706658f3e9 --llvm-profdata /home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --llvm-cov /home/ubuntu/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --output-dir /home/blockchain/coverage/min_set/merged_results --workers 8 --html-report
```