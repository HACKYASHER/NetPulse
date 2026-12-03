.pragma library

function format(milliseconds, status, english, precision) {
    if (typeof milliseconds === "number" && isFinite(milliseconds))
        return (precision === undefined ? Math.round(milliseconds) : milliseconds.toFixed(precision)) + " ms"
    if (status === "timeout")
        return english ? "Timed out" : "Тайм-аут"
    if (status === "failed")
        return "N/A"
    return "—"
}
