package ai.relatedb;

import com.fasterxml.jackson.annotation.JsonProperty;

/**
 * The vector scans one operator ran, by the path that served each (ADR-0705):
 * the packed matrix, or the value sweep it declined to. Present on
 * {@link PlanActual#vectorScan} only when a vector scan ran on the operator.
 */
public class PlanVectorScan {
    public long matrix;
    @JsonProperty("value_scan")
    public long valueScan;
}
