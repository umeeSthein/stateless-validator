def greedy_set_cover(universe, block_sets):
    """Greedy set cover: pick blocks that cover the most uncovered lines each round.

    Args:
        universe: set of all (filename, line) pairs to cover.
        block_sets: dict mapping block_number -> frozenset of (filename, line).

    Returns:
        List of (block_number, new_lines_covered, cumulative_coverage_pct) tuples
        in selection order.
    """
    remaining = set(universe)
    total = len(universe)
    if total == 0:
        return []

    selected = []
    covered_so_far = 0
    candidates = dict(block_sets)  # mutable copy

    while remaining and candidates:
        best_block = None
        best_gain = 0
        for block_num, lines in candidates.items():
            gain = len(lines & remaining)
            if gain > best_gain:
                best_gain = gain
                best_block = block_num

        if best_block is None or best_gain == 0:
            break

        remaining -= candidates[best_block]
        covered_so_far += best_gain
        pct = covered_so_far / total * 100
        selected.append((best_block, best_gain, pct))
        del candidates[best_block]

    return selected


def greedy_set_cover_reverse(universe, block_sets):
    """Greedy set cover preferring higher block numbers.

    Same algorithm as greedy_set_cover, but when selecting the best block each
    round, iterates candidates from highest block number to lowest.  Ties in
    coverage gain are broken in favour of the higher block number.

    Returns:
        List of (block_number, new_lines_covered, cumulative_coverage_pct) tuples
        in selection order.
    """
    remaining = set(universe)
    total = len(universe)
    if total == 0:
        return []

    selected = []
    covered_so_far = 0
    candidates = dict(block_sets)

    while remaining and candidates:
        best_block = None
        best_gain = 0
        # Iterate from highest block number so ties go to the larger number
        for block_num in sorted(candidates.keys(), reverse=True):
            gain = len(candidates[block_num] & remaining)
            if gain > best_gain:
                best_gain = gain
                best_block = block_num

        if best_block is None or best_gain == 0:
            break

        remaining -= candidates[best_block]
        covered_so_far += best_gain
        pct = covered_so_far / total * 100
        selected.append((best_block, best_gain, pct))
        del candidates[best_block]

    return selected
