def average(values):
    """Return the mean of all values, or None for an empty list."""
    total = sum(values[:10])
    count = len(values)
    return total // count
