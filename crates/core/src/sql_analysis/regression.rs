//! Performance regression detection and analysis
//!
//! This module provides sophisticated detection of performance regressions
//! by analyzing query execution patterns over time and identifying anomalies.

use crate::analysis::consolidated_config::RegressionThresholds;
// Only the statistical detector / engine carry a RegressionDetectionConfig; the
// basic engine uses RegressionThresholds. Gate the import so the embeddable
// (no-feature) build stays warning-clean.
#[cfg(feature = "regression-analysis")]
use crate::analysis::consolidated_config::RegressionDetectionConfig;
#[cfg(feature = "regression-analysis")]
use crate::sql_analysis::statistics::StatisticalCalculator;
#[cfg(feature = "regression-analysis")]
use anyhow::Result;
#[cfg(feature = "regression-analysis")]
use chrono::Timelike;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(feature = "regression-analysis")]
use std::collections::BTreeMap;

/// Performance regression analysis result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionAnalysis {
    /// Overall regression status
    pub status: RegressionStatus,
    /// Individual metric regressions
    pub metric_regressions: Vec<MetricRegression>,
    /// Time-based analysis
    pub temporal_analysis: TemporalAnalysis,
    /// Statistical analysis
    pub statistical_analysis: StatisticalAnalysis,
    /// Recommended actions
    pub recommendations: Vec<RegressionRecommendation>,
    /// Confidence level in the analysis
    pub confidence_level: ConfidenceLevel,
}

/// Overall regression status
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RegressionStatus {
    /// No regression detected
    None,
    /// Minor regression detected
    Minor,
    /// Significant regression detected
    Significant,
    /// Critical regression detected
    Critical,
    /// Insufficient data for analysis
    InsufficientData,
}

/// Individual metric regression
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricRegression {
    /// Metric being analyzed
    pub metric: PerformanceMetric,
    /// Regression severity
    pub severity: RegressionSeverity,
    /// Current value
    pub current_value: f64,
    /// Baseline value for comparison
    pub baseline_value: f64,
    /// Percentage change
    pub percentage_change: f64,
    /// Two-sided p-value of the difference between baseline and current
    /// executions (lower = less likely to be chance)
    pub statistical_significance: f64,
    /// Time when regression started
    pub regression_start: Option<DateTime<Utc>>,
}

/// Performance metrics that can regress
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PerformanceMetric {
    /// Average execution time
    AvgExecutionTime,
    /// Maximum execution time
    MaxExecutionTime,
    /// 95th percentile execution time
    P95ExecutionTime,
    /// 99th percentile execution time
    P99ExecutionTime,
    /// Execution frequency
    ExecutionFrequency,
    /// Memory usage
    MemoryUsage,
    /// CPU usage
    CpuUsage,
    /// IO operations
    IoOperations,
    /// Cache hit ratio
    CacheHitRatio,
}

/// Severity of regression
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RegressionSeverity {
    /// Less than 10% degradation
    Low,
    /// 10-25% degradation
    Medium,
    /// 25-50% degradation
    High,
    /// More than 50% degradation
    Critical,
}

/// Time-based analysis of performance
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalAnalysis {
    /// Analysis period covered
    pub analysis_period: TimePeriod,
    /// Trend direction
    pub trend: TrendDirection,
    /// Trend strength (0.0 to 1.0)
    pub trend_strength: f64,
    /// Seasonality detected
    pub seasonality: Option<SeasonalityPattern>,
    /// Change points detected
    pub change_points: Vec<ChangePoint>,
}

/// Time period for analysis
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimePeriod {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub duration_hours: i64,
}

/// Direction of performance trend
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TrendDirection {
    Improving,
    Stable,
    Degrading,
    Volatile,
}

/// Seasonality pattern in performance
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeasonalityPattern {
    /// Type of seasonality
    pub pattern_type: SeasonalityType,
    /// Strength of seasonal effect
    pub strength: f64,
    /// Peak performance periods
    pub peak_periods: Vec<TimePeriod>,
    /// Low performance periods
    pub low_periods: Vec<TimePeriod>,
}

/// Type of seasonal pattern
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SeasonalityType {
    Hourly,
    Daily,
    Weekly,
    Monthly,
}

/// Change point in performance timeline
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangePoint {
    /// When the change occurred
    pub timestamp: DateTime<Utc>,
    /// Type of change
    pub change_type: ChangeType,
    /// Magnitude of change
    pub magnitude: f64,
    /// Confidence in detection
    pub confidence: f64,
    /// Possible causes
    pub possible_causes: Vec<String>,
}

/// Type of performance change
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ChangeType {
    /// Sudden improvement
    Improvement,
    /// Sudden degradation  
    Degradation,
    /// Change in variance
    VarianceChange,
    /// Trend change
    TrendChange,
}

/// Statistical analysis of performance data
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatisticalAnalysis {
    /// Statistical tests performed
    pub tests_performed: Vec<StatisticalTest>,
    /// Distribution analysis
    pub distribution: DistributionAnalysis,
    /// Anomaly detection results
    pub anomalies: Vec<AnomalyDetection>,
    /// Correlation analysis
    pub correlations: Vec<CorrelationAnalysis>,
}

/// Statistical test result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatisticalTest {
    /// Test name
    pub test_name: String,
    /// Test statistic value
    pub test_statistic: f64,
    /// P-value
    pub p_value: f64,
    /// Is result significant?
    pub is_significant: bool,
    /// Interpretation
    pub interpretation: String,
}

/// Distribution analysis results
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistributionAnalysis {
    /// Distribution type
    pub distribution_type: DistributionType,
    /// Mean value
    pub mean: f64,
    /// Standard deviation
    pub std_dev: f64,
    /// Skewness
    pub skewness: f64,
    /// Kurtosis
    pub kurtosis: f64,
    /// Outlier percentage
    pub outlier_percentage: f64,
}

/// Type of statistical distribution
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DistributionType {
    Normal,
    LogNormal,
    Exponential,
    Uniform,
    Bimodal,
    Unknown,
}

/// Anomaly detection result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnomalyDetection {
    /// Timestamp of anomaly
    pub timestamp: DateTime<Utc>,
    /// Anomaly score (higher = more anomalous)
    pub score: f64,
    /// Expected value
    pub expected_value: f64,
    /// Actual value
    pub actual_value: f64,
    /// Anomaly type
    pub anomaly_type: AnomalyType,
}

/// Type of anomaly
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AnomalyType {
    HighValue,
    LowValue,
    Spike,
    Drop,
    ContextualAnomaly,
}

/// Correlation analysis between metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorrelationAnalysis {
    /// First metric
    pub metric1: PerformanceMetric,
    /// Second metric
    pub metric2: PerformanceMetric,
    /// Correlation coefficient
    pub correlation: f64,
    /// Correlation strength
    pub strength: CorrelationStrength,
    /// Lag in correlation (if any)
    pub lag_minutes: Option<i64>,
}

/// Strength of correlation
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CorrelationStrength {
    VeryWeak,   // |r| < 0.3
    Weak,       // 0.3 <= |r| < 0.5
    Moderate,   // 0.5 <= |r| < 0.7
    Strong,     // 0.7 <= |r| < 0.9
    VeryStrong, // |r| >= 0.9
}

/// Regression recommendation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionRecommendation {
    /// Type of recommendation
    pub recommendation_type: RecommendationType,
    /// Priority level
    pub priority: Priority,
    /// Description
    pub description: String,
    /// Expected impact
    pub expected_impact: ImpactLevel,
    /// Implementation effort
    pub effort_level: EffortLevel,
    /// Specific actions to take
    pub actions: Vec<String>,
}

/// Type of regression recommendation
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RecommendationType {
    /// Immediate investigation needed
    Investigation,
    /// Query optimization required
    Optimization,
    /// Infrastructure scaling needed
    Scaling,
    /// Monitoring enhancement
    Monitoring,
    /// Configuration tuning
    Configuration,
    /// Data maintenance
    Maintenance,
}

/// Priority level
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Priority {
    Low,
    Medium,
    High,
    Critical,
}

/// Impact level
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ImpactLevel {
    Low,
    Medium,
    High,
}

/// Effort level for implementation
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EffortLevel {
    Low,
    Medium,
    High,
}

/// Confidence level in analysis
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConfidenceLevel {
    Low,      // < 70%
    Medium,   // 70-85%
    High,     // 85-95%
    VeryHigh, // > 95%
}

/// Performance data point for analysis
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceDataPoint {
    pub timestamp: DateTime<Utc>,
    pub execution_time_ms: f64,
    pub memory_usage_mb: Option<f64>,
    pub cpu_usage_percent: Option<f64>,
    pub io_operations: Option<u64>,
    pub cache_hit_ratio: Option<f64>,
}

/// Significance level for the engines that carry no `RegressionDetectionConfig`.
const DEFAULT_SIGNIFICANCE_LEVEL: f64 = 0.05;

/// Shortest duration used on the log scale. PostgreSQL logs durations with
/// microsecond resolution, so `0.000 ms` means "below this".
const MIN_LOGGED_DURATION_MS: f64 = 0.001;

/// Two-sided p-value of a Mann-Whitney U test between two samples.
///
/// Query latencies are heavily skewed, so a test on means reacts to a few slow
/// executions. This test uses only the order of the values. It uses the normal
/// approximation with tie and continuity corrections; below eight values in
/// total (4 + 4), two distinct samples cannot reach p < 0.05.
fn mann_whitney_p_value(a: &[f64], b: &[f64]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 1.0;
    }

    let mut pooled: Vec<(f64, bool)> = a
        .iter()
        .map(|&v| (v, true))
        .chain(b.iter().map(|&v| (v, false)))
        .collect();
    pooled.sort_by(|x, y| x.0.total_cmp(&y.0));

    // Sum the ranks of `a`, giving tied values their average rank.
    let mut rank_sum_a = 0.0;
    let mut tie_term = 0.0;
    let mut ranked = 0usize;
    for group in pooled.chunk_by(|x, y| x.0 == y.0) {
        let ties = group.len() as f64;
        let average_rank = ranked as f64 + (ties + 1.0) / 2.0;
        rank_sum_a += average_rank * group.iter().filter(|(_, in_a)| *in_a).count() as f64;
        tie_term += ties.powi(3) - ties;
        ranked += group.len();
    }

    let (n_a, n_b) = (a.len() as f64, b.len() as f64);
    let n = n_a + n_b;
    let u = rank_sum_a - n_a * (n_a + 1.0) / 2.0;
    let variance = n_a * n_b / 12.0 * (n + 1.0 - tie_term / (n * (n - 1.0)));
    if variance <= 0.0 {
        return 1.0; // All values are equal.
    }
    let z = ((u - n_a * n_b / 2.0).abs() - 0.5).max(0.0) / variance.sqrt();
    erfc(z / std::f64::consts::SQRT_2).min(1.0)
}

/// Complementary error function for `x >= 0` (Chebyshev fit from Numerical
/// Recipes, relative error below 1.2e-7). Kept local because `statrs` is
/// optional and the basic engine must work without it.
fn erfc(x: f64) -> f64 {
    const COEFFICIENTS: [f64; 10] = [
        0.17087277,
        -0.82215223,
        1.48851587,
        -1.13520398,
        0.27886807,
        -0.18628806,
        0.09678418,
        0.37409196,
        1.00002368,
        -1.26551223,
    ];
    let t = 1.0 / (1.0 + 0.5 * x);
    let polynomial = COEFFICIENTS.iter().fold(0.0, |acc, c| acc * t + c);
    t * (polynomial - x * x).exp()
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Relative slowdown of a typical execution (0.5 = 50% slower).
///
/// This is the smaller of the change in the mean and the change in the
/// geometric mean. A few very slow executions move the mean a lot but the
/// geometric mean only a little, so they cannot inflate the severity. Returns
/// 0.0 when the baseline is zero, because a ratio against it is undefined.
fn typical_change(baseline: &[f64], current: &[f64]) -> f64 {
    let baseline_mean = mean(baseline);
    if baseline_mean <= 0.0 || !baseline_mean.is_finite() {
        return 0.0;
    }
    let mean_change = (mean(current) - baseline_mean) / baseline_mean;

    let mean_log = |values: &[f64]| {
        values
            .iter()
            .map(|v| v.max(MIN_LOGGED_DURATION_MS).ln())
            .sum::<f64>()
            / values.len().max(1) as f64
    };
    let geometric_change = (mean_log(current) - mean_log(baseline)).exp() - 1.0;

    let change = mean_change.min(geometric_change);
    if change.is_finite() { change } else { 0.0 }
}

/// Performance regression detector
#[cfg(feature = "regression-analysis")]
pub struct RegressionDetector {
    config: RegressionDetectionConfig,
    /// Statistical calculator with proper implementations
    stats_calc: StatisticalCalculator,
}

#[cfg(feature = "regression-analysis")]
impl Default for RegressionDetector {
    fn default() -> Self {
        use crate::analysis::consolidated_config::WorkloadContext;
        let workload = WorkloadContext::default();
        let config = RegressionDetectionConfig::for_workload(&workload);
        Self {
            stats_calc: StatisticalCalculator::new()
                .with_significance_level(config.significance_level),
            config,
        }
    }
}

#[cfg(feature = "regression-analysis")]
impl RegressionDetector {
    /// Create detector with specific configuration
    pub fn with_config(config: &RegressionDetectionConfig) -> Self {
        Self {
            stats_calc: StatisticalCalculator::new()
                .with_significance_level(config.significance_level),
            config: config.clone(),
        }
    }
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure detector with custom thresholds
    pub fn with_thresholds(mut self, thresholds: RegressionThresholds) -> Self {
        self.config.regression_thresholds = thresholds;
        self
    }

    /// Configure detector with custom significance level
    pub fn with_significance_level(mut self, level: f64) -> Self {
        self.config.significance_level = level;
        self.stats_calc = self.stats_calc.with_significance_level(level);
        self
    }

    /// Analyze performance data for regressions
    pub fn analyze(&self, data: &[PerformanceDataPoint]) -> Result<RegressionAnalysis> {
        if data.len() < self.config.min_data_points.max(2) {
            return Ok(self.create_insufficient_data_analysis());
        }

        // Baseline/current splits, trend halves, and the analysis period all
        // assume chronological order, but callers feed data in parse order
        // (which with multiple log files is arbitrary). Sort defensively.
        let mut sorted;
        let data = if data.is_sorted_by_key(|p| p.timestamp) {
            data
        } else {
            sorted = data.to_vec();
            sorted.sort_by_key(|p| p.timestamp);
            &sorted[..]
        };

        let temporal_analysis = self.analyze_temporal_patterns(data)?;
        let statistical_analysis = self.perform_statistical_analysis(data)?;
        let metric_regressions = self.detect_metric_regressions(data)?;
        let status = self.determine_overall_status(&metric_regressions);
        let recommendations = self.generate_recommendations(
            &metric_regressions,
            &temporal_analysis,
            &statistical_analysis,
        );
        let confidence_level = self.calculate_confidence_level(&statistical_analysis, data.len());

        Ok(RegressionAnalysis {
            status,
            metric_regressions,
            temporal_analysis,
            statistical_analysis,
            recommendations,
            confidence_level,
        })
    }

    /// Analyze temporal patterns in the data
    fn analyze_temporal_patterns(&self, data: &[PerformanceDataPoint]) -> Result<TemporalAnalysis> {
        let start = data.first().unwrap().timestamp;
        let end = data.last().unwrap().timestamp;
        let duration = end.signed_duration_since(start);

        let analysis_period = TimePeriod {
            start,
            end,
            duration_hours: duration.num_hours(),
        };

        let trend = self.calculate_trend(data);
        let trend_strength = self.calculate_trend_strength(data);
        let seasonality = self.detect_seasonality(data);
        let change_points = self.detect_change_points(data)?;

        Ok(TemporalAnalysis {
            analysis_period,
            trend,
            trend_strength,
            seasonality,
            change_points,
        })
    }

    /// Calculate overall trend direction
    fn calculate_trend(&self, data: &[PerformanceDataPoint]) -> TrendDirection {
        let mid_point = data.len() / 2;
        if mid_point == 0 {
            return TrendDirection::Stable;
        }
        let first_half_avg = self.calculate_average_execution_time(&data[..mid_point]);
        let second_half_avg = self.calculate_average_execution_time(&data[mid_point..]);

        let change_ratio = if first_half_avg > 0.0 && first_half_avg.is_finite() {
            let ratio = (second_half_avg - first_half_avg) / first_half_avg;
            if ratio.is_finite() { ratio } else { 0.0 }
        } else {
            0.0
        };
        let overall_avg = self.calculate_average_execution_time(data);
        let cv = if overall_avg > 0.0 && overall_avg.is_finite() {
            let variance = self.calculate_variance(data);
            (variance.sqrt() / overall_avg).abs()
        } else {
            0.0
        };

        // High coefficient of variation indicates volatility
        if cv > 0.5 {
            return TrendDirection::Volatile;
        }

        // A direction needs more than a difference between two sample means.
        let values = Self::execution_times(data);
        let (first_half, second_half) = values.split_at(mid_point);
        if mann_whitney_p_value(first_half, second_half) >= self.config.significance_level {
            return TrendDirection::Stable;
        }

        match change_ratio {
            r if r > 0.05 => TrendDirection::Degrading,
            r if r < -0.05 => TrendDirection::Improving,
            _ => TrendDirection::Stable,
        }
    }

    /// Calculate trend strength (0.0 to 1.0)
    fn calculate_trend_strength(&self, data: &[PerformanceDataPoint]) -> f64 {
        // Use linear regression to calculate R-squared
        let n = data.len() as f64;
        let x_mean = (n - 1.0) / 2.0; // Time index mean
        let y_mean = self.calculate_average_execution_time(data);

        let mut ss_tot = 0.0;
        let mut ss_res = 0.0;
        let mut slope_num = 0.0;
        let mut slope_den = 0.0;

        for (i, point) in data.iter().enumerate() {
            let x = i as f64;
            let y = point.execution_time_ms;

            ss_tot += (y - y_mean).powi(2);
            slope_num += (x - x_mean) * (y - y_mean);
            slope_den += (x - x_mean).powi(2);
        }

        if slope_den == 0.0 {
            return 0.0;
        }

        let slope = slope_num / slope_den;
        let intercept = y_mean - slope * x_mean;

        for (i, point) in data.iter().enumerate() {
            let x = i as f64;
            let y = point.execution_time_ms;
            let predicted = slope * x + intercept;
            ss_res += (y - predicted).powi(2);
        }

        (if ss_tot == 0.0 {
            0.0
        } else {
            1.0 - (ss_res / ss_tot)
        })
        .clamp(0.0, 1.0)
    }

    /// Detect seasonal patterns
    fn detect_seasonality(&self, data: &[PerformanceDataPoint]) -> Option<SeasonalityPattern> {
        // Simplified seasonality detection
        // In a real implementation, you'd use FFT or autocorrelation
        if data.len() < 168 {
            // Need at least a week of hourly data
            return None;
        }

        // Group by hour of day
        let mut hourly_data: BTreeMap<u32, Vec<f64>> = BTreeMap::new();
        for point in data {
            let hour = point.timestamp.hour();
            hourly_data
                .entry(hour)
                .or_default()
                .push(point.execution_time_ms);
        }

        // Only hours that actually have observations. Treating an unobserved
        // hour as 0.0 and dividing by a fixed 24 understated the mean and
        // inflated the variance, so any log that does not span full days
        // uniformly — business-hours-only traffic, say — reported a
        // "significant daily pattern" that is an artefact of the missing hours.
        let hourly_averages: Vec<f64> = (0..24)
            .filter_map(|hour| {
                hourly_data
                    .get(&hour)
                    .filter(|values| !values.is_empty())
                    .map(|values| values.iter().sum::<f64>() / values.len() as f64)
            })
            .collect();

        // With fewer than a few populated buckets there is no daily shape to
        // speak of.
        if hourly_averages.len() < 4 {
            return None;
        }

        let populated = hourly_averages.len() as f64;
        let overall_avg = hourly_averages.iter().sum::<f64>() / populated;
        if overall_avg <= 0.0 || !overall_avg.is_finite() {
            return None;
        }

        let variance = hourly_averages
            .iter()
            .map(|avg| (avg - overall_avg).powi(2))
            .sum::<f64>()
            / populated;

        let strength = (variance.sqrt() / overall_avg).min(1.0);

        if strength > 0.2 {
            // Significant daily pattern
            Some(SeasonalityPattern {
                pattern_type: SeasonalityType::Daily,
                strength,
                peak_periods: Vec::new(), // Would be calculated in full implementation
                low_periods: Vec::new(),
            })
        } else {
            None
        }
    }

    /// Detect change points in performance
    fn detect_change_points(&self, data: &[PerformanceDataPoint]) -> Result<Vec<ChangePoint>> {
        let window_size = (data.len() / 10).clamp(5, 50); // Adaptive window size
        let values = Self::execution_times(data);
        let windows = |i: usize| (&values[i - window_size..i], &values[i..i + window_size]);

        // Sliding windows see one step at several neighbouring positions. Keep
        // only the position with the largest change from each unbroken run.
        let mut peaks: Vec<(usize, f64)> = Vec::new();
        let mut previous: Option<(usize, bool)> = None;
        for i in window_size..values.len().saturating_sub(window_size) {
            let (before, after) = windows(i);
            let before_avg = mean(before);
            if before_avg <= 0.0 {
                continue; // The relative change is undefined.
            }
            let change = (mean(after) - before_avg) / before_avg;
            if change.abs() <= 0.2 {
                continue; // 20% change threshold
            }

            let slower = change > 0.0;
            match peaks.last_mut() {
                Some(peak) if previous == Some((i - 1, slower)) => {
                    if change.abs() > peak.1.abs() {
                        *peak = (i, change);
                    }
                }
                _ => peaks.push((i, change)),
            }
            previous = Some((i, slower));
        }

        Ok(peaks
            .into_iter()
            .filter(|&(i, _)| {
                let (before, after) = windows(i);
                mann_whitney_p_value(before, after) < self.config.significance_level
            })
            .map(|(i, change)| ChangePoint {
                timestamp: data[i].timestamp,
                change_type: if change > 0.0 {
                    ChangeType::Degradation
                } else {
                    ChangeType::Improvement
                },
                magnitude: change.abs(),
                confidence: 0.8, // Simplified confidence calculation
                possible_causes: self.infer_possible_causes(change),
            })
            .collect())
    }

    /// Infer possible causes of performance changes
    fn infer_possible_causes(&self, change_magnitude: f64) -> Vec<String> {
        let mut causes = Vec::new();

        if change_magnitude > 0.5 {
            causes.push("Major system change or deployment".to_string());
            causes.push("Infrastructure issue or resource contention".to_string());
        } else if change_magnitude > 0.2 {
            causes.push("Query plan change".to_string());
            causes.push("Index modification or corruption".to_string());
            causes.push("Data growth or distribution change".to_string());
        } else {
            causes.push("Minor configuration change".to_string());
            causes.push("Normal system variation".to_string());
        }

        causes
    }

    /// Perform statistical analysis
    fn perform_statistical_analysis(
        &self,
        data: &[PerformanceDataPoint],
    ) -> Result<StatisticalAnalysis> {
        let distribution = self.analyze_distribution(data);
        let anomalies = self.detect_anomalies(data);
        let tests_performed = self.perform_statistical_tests(data);
        let correlations = self.analyze_correlations(data);

        Ok(StatisticalAnalysis {
            tests_performed,
            distribution,
            anomalies,
            correlations,
        })
    }

    /// Analyze data distribution using corrected statistical calculations
    fn analyze_distribution(&self, data: &[PerformanceDataPoint]) -> DistributionAnalysis {
        let values: Vec<f64> = data.iter().map(|p| p.execution_time_ms).collect();

        if values.is_empty() {
            return DistributionAnalysis {
                distribution_type: DistributionType::Unknown,
                mean: 0.0,
                std_dev: 0.0,
                skewness: 0.0,
                kurtosis: 0.0,
                outlier_percentage: 0.0,
            };
        }

        let mean = values.iter().sum::<f64>() / values.len() as f64;
        // Use proper sample standard deviation (N-1)
        let std_dev = self.stats_calc.sample_std_dev(&values);

        // Calculate proper skewness and kurtosis with bias correction
        let skewness = self.stats_calc.skewness(&values);
        let kurtosis = self.stats_calc.excess_kurtosis(&values);

        // Detect outliers using proper IQR method with interpolation
        let outlier_indices = self
            .stats_calc
            .detect_iqr_outliers(&values)
            .unwrap_or_else(|_| Vec::new());
        let outlier_percentage = outlier_indices.len() as f64 / values.len() as f64 * 100.0;

        // Classify distribution type
        let distribution_type = self.classify_distribution(skewness, kurtosis);

        DistributionAnalysis {
            distribution_type,
            mean,
            std_dev,
            skewness,
            kurtosis,
            outlier_percentage,
        }
    }

    /// Classify distribution type
    fn classify_distribution(&self, skewness: f64, kurtosis: f64) -> DistributionType {
        if skewness.abs() < 0.5 && kurtosis.abs() < 0.5 {
            DistributionType::Normal
        } else if skewness > 1.0 {
            DistributionType::LogNormal
        } else if kurtosis < -1.0 {
            DistributionType::Uniform
        } else {
            DistributionType::Unknown
        }
    }

    /// Detect anomalies using modified Z-score (more robust than simple Z-score)
    fn detect_anomalies(&self, data: &[PerformanceDataPoint]) -> Vec<AnomalyDetection> {
        let values: Vec<f64> = data.iter().map(|p| p.execution_time_ms).collect();

        // Use modified Z-score for more robust anomaly detection
        let anomaly_info = self
            .stats_calc
            .detect_anomalies_modified_zscore(&values, 3.5);
        // Finding the median sorts all values, so do it once and not per anomaly.
        let median = self.stats_calc.quantile(&values, 0.5).unwrap_or(0.0);

        anomaly_info
            .into_iter()
            .map(|info| {
                let point = &data[info.index];
                let anomaly_type = if info.modified_zscore > 4.0 {
                    if info.value > median {
                        AnomalyType::Spike
                    } else {
                        AnomalyType::Drop
                    }
                } else if info.value > median {
                    AnomalyType::HighValue
                } else {
                    AnomalyType::LowValue
                };

                AnomalyDetection {
                    timestamp: point.timestamp,
                    score: info.modified_zscore.abs(),
                    expected_value: median,
                    actual_value: info.value,
                    anomaly_type,
                }
            })
            .collect()
    }

    /// Perform statistical tests using proper implementations
    fn perform_statistical_tests(&self, data: &[PerformanceDataPoint]) -> Vec<StatisticalTest> {
        let mut tests = Vec::new();
        let values: Vec<f64> = data.iter().map(|p| p.execution_time_ms).collect();

        // Proper normality test using Jarque-Bera
        if let Ok(normality_result) = self.stats_calc.normality_test(&values) {
            tests.push(StatisticalTest {
                test_name: normality_result.test_name,
                test_statistic: normality_result.test_statistic,
                p_value: normality_result.p_value,
                is_significant: !normality_result.is_normal,
                interpretation: if normality_result.is_normal {
                    "Data appears to follow a normal distribution".to_string()
                } else {
                    format!("Data significantly deviates from normal distribution (skewness: {:.3}, kurtosis: {:.3})", 
                           normality_result.skewness, normality_result.kurtosis)
                },
            });
        }

        tests
    }

    /// Analyze correlations between metrics
    fn analyze_correlations(&self, data: &[PerformanceDataPoint]) -> Vec<CorrelationAnalysis> {
        let mut correlations = Vec::new();

        // Correlation between execution time and memory usage
        if data.iter().any(|p| p.memory_usage_mb.is_some()) {
            let exec_times: Vec<f64> = data.iter().map(|p| p.execution_time_ms).collect();
            let memory_usage: Vec<f64> = data.iter().filter_map(|p| p.memory_usage_mb).collect();

            if memory_usage.len() == exec_times.len()
                && memory_usage.len() >= 3
                && let Ok(correlation) = self.stats_calc.correlation(&exec_times, &memory_usage)
            {
                let strength = self.classify_correlation_strength(correlation);

                correlations.push(CorrelationAnalysis {
                    metric1: PerformanceMetric::AvgExecutionTime,
                    metric2: PerformanceMetric::MemoryUsage,
                    correlation,
                    strength,
                    lag_minutes: None,
                });
            }
        }

        // Correlation between execution time and CPU usage
        if data.iter().any(|p| p.cpu_usage_percent.is_some()) {
            let exec_times: Vec<f64> = data.iter().map(|p| p.execution_time_ms).collect();
            let cpu_usage: Vec<f64> = data.iter().filter_map(|p| p.cpu_usage_percent).collect();

            if cpu_usage.len() == exec_times.len()
                && cpu_usage.len() >= 3
                && let Ok(correlation) = self.stats_calc.correlation(&exec_times, &cpu_usage)
            {
                let strength = self.classify_correlation_strength(correlation);

                correlations.push(CorrelationAnalysis {
                    metric1: PerformanceMetric::AvgExecutionTime,
                    metric2: PerformanceMetric::CpuUsage,
                    correlation,
                    strength,
                    lag_minutes: None,
                });
            }
        }

        correlations
    }

    /// Classify correlation strength
    fn classify_correlation_strength(&self, correlation: f64) -> CorrelationStrength {
        let abs_corr = correlation.abs();
        match abs_corr {
            r if r >= 0.9 => CorrelationStrength::VeryStrong,
            r if r >= 0.7 => CorrelationStrength::Strong,
            r if r >= 0.5 => CorrelationStrength::Moderate,
            r if r >= 0.3 => CorrelationStrength::Weak,
            _ => CorrelationStrength::VeryWeak,
        }
    }

    /// Detect regressions in individual metrics
    fn detect_metric_regressions(
        &self,
        data: &[PerformanceDataPoint],
    ) -> Result<Vec<MetricRegression>> {
        let mut regressions = Vec::new();

        // Split data into baseline and current periods
        let split_point = data.len() * 3 / 4; // Use last 25% as current period
        let values = Self::execution_times(data);
        let (baseline, current) = values.split_at(split_point);

        let baseline_avg = mean(baseline);
        let current_avg = mean(current);
        if baseline_avg <= 0.0 {
            return Ok(regressions);
        }

        // Only slower-than-baseline counts as a regression; a large negative
        // change is an improvement and must not be reported as Critical.
        let change = typical_change(baseline, current);
        let p_value = mann_whitney_p_value(baseline, current);
        if change > self.config.regression_thresholds.minor_threshold
            && p_value < self.config.significance_level
        {
            regressions.push(MetricRegression {
                metric: PerformanceMetric::AvgExecutionTime,
                severity: self.classify_regression_severity(change),
                current_value: current_avg,
                baseline_value: baseline_avg,
                percentage_change: (current_avg - baseline_avg) / baseline_avg * 100.0,
                statistical_significance: p_value,
                regression_start: Some(data[split_point].timestamp),
            });
        }

        Ok(regressions)
    }

    /// Classify regression severity
    fn classify_regression_severity(&self, change_percentage: f64) -> RegressionSeverity {
        if change_percentage >= self.config.regression_thresholds.critical_threshold {
            RegressionSeverity::Critical
        } else if change_percentage >= self.config.regression_thresholds.significant_threshold {
            RegressionSeverity::High
        } else if change_percentage >= self.config.regression_thresholds.minor_threshold {
            RegressionSeverity::Medium
        } else {
            RegressionSeverity::Low
        }
    }

    fn execution_times(data: &[PerformanceDataPoint]) -> Vec<f64> {
        data.iter().map(|p| p.execution_time_ms).collect()
    }

    /// Calculate average execution time
    fn calculate_average_execution_time(&self, data: &[PerformanceDataPoint]) -> f64 {
        if data.is_empty() {
            return 0.0;
        }
        data.iter().map(|p| p.execution_time_ms).sum::<f64>() / data.len() as f64
    }

    /// Calculate variance of execution times using proper sample variance
    fn calculate_variance(&self, data: &[PerformanceDataPoint]) -> f64 {
        if data.len() < 2 {
            return 0.0;
        }

        let values: Vec<f64> = data.iter().map(|p| p.execution_time_ms).collect();
        self.stats_calc.sample_variance(&values)
    }

    /// Determine overall regression status
    fn determine_overall_status(&self, regressions: &[MetricRegression]) -> RegressionStatus {
        if regressions.is_empty() {
            return RegressionStatus::None;
        }

        let max_severity = regressions
            .iter()
            .map(|r| &r.severity)
            .max_by_key(|s| match s {
                RegressionSeverity::Low => 1,
                RegressionSeverity::Medium => 2,
                RegressionSeverity::High => 3,
                RegressionSeverity::Critical => 4,
            });

        match max_severity {
            Some(RegressionSeverity::Critical) => RegressionStatus::Critical,
            Some(RegressionSeverity::High) => RegressionStatus::Significant,
            Some(RegressionSeverity::Medium) => RegressionStatus::Significant,
            Some(RegressionSeverity::Low) => RegressionStatus::Minor,
            None => RegressionStatus::None,
        }
    }

    /// Generate recommendations based on analysis
    fn generate_recommendations(
        &self,
        regressions: &[MetricRegression],
        temporal: &TemporalAnalysis,
        statistical: &StatisticalAnalysis,
    ) -> Vec<RegressionRecommendation> {
        let mut recommendations = Vec::new();

        // Regression-based recommendations
        for regression in regressions {
            match regression.severity {
                RegressionSeverity::Critical => {
                    recommendations.push(RegressionRecommendation {
                        recommendation_type: RecommendationType::Investigation,
                        priority: Priority::Critical,
                        description: format!(
                            "Critical performance regression detected in {:?}",
                            regression.metric
                        ),
                        expected_impact: ImpactLevel::High,
                        effort_level: EffortLevel::High,
                        actions: vec![
                            "Immediately investigate query execution plans".to_string(),
                            "Check for recent system changes or deployments".to_string(),
                            "Review database statistics and indexes".to_string(),
                        ],
                    });
                }
                RegressionSeverity::High => {
                    recommendations.push(RegressionRecommendation {
                        recommendation_type: RecommendationType::Optimization,
                        priority: Priority::High,
                        description: "Significant performance degradation requires optimization"
                            .to_string(),
                        expected_impact: ImpactLevel::High,
                        effort_level: EffortLevel::Medium,
                        actions: vec![
                            "Analyze query execution plans for changes".to_string(),
                            "Consider query rewriting or index optimization".to_string(),
                        ],
                    });
                }
                _ => {
                    recommendations.push(RegressionRecommendation {
                        recommendation_type: RecommendationType::Monitoring,
                        priority: Priority::Medium,
                        description: "Minor performance degradation detected".to_string(),
                        expected_impact: ImpactLevel::Medium,
                        effort_level: EffortLevel::Low,
                        actions: vec![
                            "Continue monitoring performance trends".to_string(),
                            "Schedule regular performance review".to_string(),
                        ],
                    });
                }
            }
        }

        // Temporal pattern recommendations
        if matches!(temporal.trend, TrendDirection::Degrading) && temporal.trend_strength > 0.7 {
            recommendations.push(RegressionRecommendation {
                recommendation_type: RecommendationType::Investigation,
                priority: Priority::High,
                description: "Strong degrading trend detected over time".to_string(),
                expected_impact: ImpactLevel::High,
                effort_level: EffortLevel::Medium,
                actions: vec![
                    "Investigate underlying cause of performance trend".to_string(),
                    "Consider proactive optimization measures".to_string(),
                ],
            });
        }

        // Anomaly-based recommendations
        if statistical.anomalies.len() > 5 {
            // High number of anomalies
            recommendations.push(RegressionRecommendation {
                recommendation_type: RecommendationType::Investigation,
                priority: Priority::Medium,
                description: "High number of performance anomalies detected".to_string(),
                expected_impact: ImpactLevel::Medium,
                effort_level: EffortLevel::Medium,
                actions: vec![
                    "Investigate causes of performance variability".to_string(),
                    "Consider system stability improvements".to_string(),
                ],
            });
        }

        recommendations
    }

    /// Calculate confidence level in the analysis
    fn calculate_confidence_level(
        &self,
        statistical: &StatisticalAnalysis,
        data_size: usize,
    ) -> ConfidenceLevel {
        let mut confidence_score = 0.0;

        // Data size factor
        confidence_score += match data_size {
            n if n >= 1000 => 0.4,
            n if n >= 500 => 0.3,
            n if n >= 100 => 0.2,
            _ => 0.1,
        };

        // Statistical significance factor
        for test in &statistical.tests_performed {
            if test.is_significant {
                confidence_score += 0.2;
            }
        }

        // Distribution normality factor
        if matches!(
            statistical.distribution.distribution_type,
            DistributionType::Normal
        ) {
            confidence_score += 0.2;
        }

        // Low anomaly factor
        if (statistical.anomalies.len() as f64) / (data_size as f64) < 0.05 {
            confidence_score += 0.2;
        }

        match confidence_score {
            s if s >= 0.95 => ConfidenceLevel::VeryHigh,
            s if s >= 0.85 => ConfidenceLevel::High,
            s if s >= 0.70 => ConfidenceLevel::Medium,
            _ => ConfidenceLevel::Low,
        }
    }

    /// Create analysis result for insufficient data
    fn create_insufficient_data_analysis(&self) -> RegressionAnalysis {
        insufficient_data_analysis()
    }
}

/// Create an analysis result representing insufficient data.
fn insufficient_data_analysis() -> RegressionAnalysis {
    RegressionAnalysis {
        status: RegressionStatus::InsufficientData,
        metric_regressions: Vec::new(),
        temporal_analysis: TemporalAnalysis {
            analysis_period: TimePeriod {
                start: Utc::now(),
                end: Utc::now(),
                duration_hours: 0,
            },
            trend: TrendDirection::Stable,
            trend_strength: 0.0,
            seasonality: None,
            change_points: Vec::new(),
        },
        statistical_analysis: StatisticalAnalysis {
            tests_performed: Vec::new(),
            distribution: DistributionAnalysis {
                distribution_type: DistributionType::Unknown,
                mean: 0.0,
                std_dev: 0.0,
                skewness: 0.0,
                kurtosis: 0.0,
                outlier_percentage: 0.0,
            },
            anomalies: Vec::new(),
            correlations: Vec::new(),
        },
        recommendations: vec![RegressionRecommendation {
            recommendation_type: RecommendationType::Monitoring,
            priority: Priority::Medium,
            description: "Collect more performance data for analysis".to_string(),
            expected_impact: ImpactLevel::Medium,
            effort_level: EffortLevel::Low,
            actions: vec![
                "Enable more detailed performance logging".to_string(),
                "Wait for more data points to accumulate".to_string(),
            ],
        }],
        confidence_level: ConfidenceLevel::Low,
    }
}

/// Turns a performance time-series into a `RegressionAnalysis`.
///
/// Callers go through this trait so the choice of engine (heuristic vs.
/// statistical) is hidden behind a single interface.
pub trait RegressionEngine {
    /// `None` when there is too little data to say anything (< 3 points).
    fn analyze(&self, data: &[PerformanceDataPoint]) -> Option<RegressionAnalysis>;
}

/// The split into earlier and later executions with the strongest evidence of a
/// change, and its p-value.
///
/// One split at the middle dilutes a slowdown that starts late: most of the
/// second half is still fast. So this also tries the last quarter (at least
/// three executions). The p-value is not corrected for the second try. For a
/// slowdown, the two tries together give about 4% false alarms at p < 0.05.
fn strongest_split(durations: &[f64]) -> (usize, f64) {
    let n = durations.len();
    let p_value_at = |split: usize| {
        let (earlier, later) = durations.split_at(split);
        mann_whitney_p_value(earlier, later)
    };
    let middle = (n / 2, p_value_at(n / 2));
    let late_split = (n * 3 / 4).min(n.saturating_sub(3));
    if late_split <= n / 2 {
        return middle;
    }
    let late = (late_split, p_value_at(late_split));
    if late.1 < middle.1 { late } else { middle }
}

/// Regression analysis for small datasets, and for builds without `statrs`.
///
/// Compares later executions with earlier ones at two split points, see
/// [`strongest_split`]. A change counts only when it is statistically
/// significant, so fewer than eight executions report no regression in
/// practice: the evidence cannot rule out chance.
/// The cutoffs are fixed constants; `thresholds` is accepted for interface
/// symmetry.
pub fn basic_regression(
    data: &[PerformanceDataPoint],
    _thresholds: &RegressionThresholds,
) -> RegressionAnalysis {
    if data.is_empty() {
        return insufficient_data_analysis();
    }

    // Sort data points by timestamp to analyze trend
    let mut sorted_points = data.to_vec();
    sorted_points.sort_by_key(|p| p.timestamp);

    // Calculate basic statistics
    let durations: Vec<f64> = sorted_points.iter().map(|p| p.execution_time_ms).collect();
    let avg_duration = durations.iter().sum::<f64>() / durations.len() as f64;

    let (split_point, p_value) = strongest_split(&durations);
    let (baseline, current) = durations.split_at(split_point);
    let baseline_avg = if baseline.is_empty() {
        avg_duration
    } else {
        mean(baseline)
    };
    let current_avg = mean(current);

    // Report no change when the difference can be chance. A zero baseline also
    // gives no change: with `auto_explain.log_min_duration = 0`, a baseline
    // of `0.000 ms` entries is routine and the ratio against it is undefined.
    let percentage_change = if p_value < DEFAULT_SIGNIFICANCE_LEVEL {
        typical_change(baseline, current) * 100.0
    } else {
        0.0
    };

    // Determine regression status based on change
    let status = if percentage_change.abs() < 5.0 {
        RegressionStatus::None
    } else if percentage_change > 5.0 && percentage_change <= 20.0 {
        RegressionStatus::Minor
    } else if percentage_change > 20.0 && percentage_change <= 50.0 {
        RegressionStatus::Significant
    } else if percentage_change > 50.0 {
        RegressionStatus::Critical
    } else {
        RegressionStatus::None // Improvement case
    };

    // Create metric regression only for slowdowns; improvements already map
    // to RegressionStatus::None above and must not surface as regressions.
    let metric_regressions = if percentage_change > 5.0 {
        vec![MetricRegression {
            metric: PerformanceMetric::AvgExecutionTime,
            severity: if percentage_change <= 20.0 {
                RegressionSeverity::Low
            } else if percentage_change <= 50.0 {
                RegressionSeverity::Medium
            } else {
                RegressionSeverity::High
            },
            current_value: current_avg,
            baseline_value: baseline_avg,
            percentage_change: (current_avg - baseline_avg) / baseline_avg * 100.0,
            statistical_significance: p_value,
            regression_start: sorted_points.get(split_point).map(|p| p.timestamp),
        }]
    } else {
        vec![]
    };

    // Generate recommendations based on the analysis
    let recommendations = if percentage_change > 20.0 {
        vec![
            RegressionRecommendation {
                recommendation_type: RecommendationType::Investigation,
                priority: Priority::Medium,
                description: format!(
                    "Query execution time increased by {:.1}% (limited data: {} executions)",
                    percentage_change,
                    data.len()
                ),
                expected_impact: ImpactLevel::Medium,
                effort_level: EffortLevel::Low,
                actions: vec![
                    "Review recent database changes".to_string(),
                    "Check for plan changes".to_string(),
                ],
            },
            RegressionRecommendation {
                recommendation_type: RecommendationType::Monitoring,
                priority: Priority::Low,
                description:
                    "Consider collecting more execution data for better regression analysis"
                        .to_string(),
                expected_impact: ImpactLevel::Low,
                effort_level: EffortLevel::Low,
                actions: vec![
                    "Increase log retention period".to_string(),
                    "Enable more detailed logging".to_string(),
                ],
            },
        ]
    } else {
        vec![RegressionRecommendation {
            recommendation_type: RecommendationType::Monitoring,
            priority: Priority::Low,
            description: format!(
                "Limited executions ({}) - need 10+ for comprehensive regression analysis",
                data.len()
            ),
            expected_impact: ImpactLevel::Low,
            effort_level: EffortLevel::Low,
            actions: vec![
                "Collect more execution samples".to_string(),
                "Monitor query over longer period".to_string(),
            ],
        }]
    };

    RegressionAnalysis {
        status,
        metric_regressions,
        temporal_analysis: TemporalAnalysis {
            analysis_period: TimePeriod {
                start: sorted_points.first().unwrap().timestamp,
                end: sorted_points.last().unwrap().timestamp,
                duration_hours: ((sorted_points.last().unwrap().timestamp
                    - sorted_points.first().unwrap().timestamp)
                    .num_seconds()
                    / 3600)
                    .max(1),
            },
            trend: if percentage_change > 5.0 {
                TrendDirection::Degrading
            } else if percentage_change < -5.0 {
                TrendDirection::Improving
            } else {
                TrendDirection::Stable
            },
            trend_strength: (percentage_change.abs() / 100.0).min(1.0),
            seasonality: None,     // Not calculated for basic analysis
            change_points: vec![], // Not calculated for basic analysis
        },
        statistical_analysis: StatisticalAnalysis {
            tests_performed: vec![],
            distribution: DistributionAnalysis {
                distribution_type: DistributionType::Normal,
                mean: avg_duration,
                std_dev: (current_avg - baseline_avg).abs().max(1.0), // Simple approximation
                skewness: 0.0,           // Not calculated for basic analysis
                kurtosis: 0.0,           // Not calculated for basic analysis
                outlier_percentage: 0.0, // Not calculated for basic analysis
            },
            anomalies: vec![],
            correlations: vec![],
        },
        recommendations,
        confidence_level: ConfidenceLevel::Low, // Low confidence for small datasets
    }
}

/// Heuristic engine with no heavy stats — always available.
///
/// Holds the logic ported into [`basic_regression`].
#[derive(Default)]
pub struct BasicRegressionEngine {
    pub thresholds: RegressionThresholds,
}

impl RegressionEngine for BasicRegressionEngine {
    fn analyze(&self, data: &[PerformanceDataPoint]) -> Option<RegressionAnalysis> {
        if data.len() < 3 {
            return None;
        }
        Some(basic_regression(data, &self.thresholds))
    }
}

/// Statistical engine backed by [`RegressionDetector`], with a heuristic fallback.
#[cfg(feature = "regression-analysis")]
pub struct StatisticalRegressionEngine {
    pub config: RegressionDetectionConfig,
}

#[cfg(feature = "regression-analysis")]
impl Default for StatisticalRegressionEngine {
    fn default() -> Self {
        use crate::analysis::consolidated_config::WorkloadContext;
        Self {
            config: RegressionDetectionConfig::for_workload(&WorkloadContext::default()),
        }
    }
}

#[cfg(feature = "regression-analysis")]
impl RegressionEngine for StatisticalRegressionEngine {
    fn analyze(&self, data: &[PerformanceDataPoint]) -> Option<RegressionAnalysis> {
        if data.len() < 3 {
            return None;
        }
        if data.len() < 10 {
            // Statistical analysis needs at least 10 data points.
            return BasicRegressionEngine::default().analyze(data);
        }
        // The detector reports InsufficientData below its own (workload-based)
        // min_data_points, which is typically larger than 10 — that comes back
        // as Ok, so it must fall back to the basic engine explicitly or the
        // 10..min_data_points band would get no analysis at all.
        match RegressionDetector::new().analyze(data) {
            Ok(analysis) if analysis.status != RegressionStatus::InsufficientData => Some(analysis),
            _ => BasicRegressionEngine::default().analyze(data),
        }
    }
}

/// The engine for this build: statistical with the feature, basic without.
pub fn default_regression_engine() -> Box<dyn RegressionEngine> {
    #[cfg(feature = "regression-analysis")]
    {
        Box::new(StatisticalRegressionEngine::default())
    }
    #[cfg(not(feature = "regression-analysis"))]
    {
        Box::new(BasicRegressionEngine::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[cfg(feature = "regression-analysis")]
    fn create_test_data(
        base_time: f64,
        trend: f64,
        noise: f64,
        count: usize,
    ) -> Vec<PerformanceDataPoint> {
        let mut data = Vec::new();
        let start_time = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();

        for i in 0..count {
            let time_factor = i as f64;
            let execution_time = base_time + trend * time_factor + noise * (i % 10) as f64;

            data.push(PerformanceDataPoint {
                timestamp: start_time + chrono::Duration::hours(i as i64),
                execution_time_ms: execution_time,
                memory_usage_mb: Some(100.0 + execution_time * 0.1),
                cpu_usage_percent: Some(20.0 + execution_time * 0.05),
                io_operations: Some((execution_time * 10.0) as u64),
                cache_hit_ratio: Some(0.95 - execution_time * 0.001),
            });
        }

        data
    }

    #[cfg(feature = "regression-analysis")]
    fn step_data(baseline_ms: f64, current_ms: f64, count: usize) -> Vec<PerformanceDataPoint> {
        // First 75% at baseline_ms, last 25% at current_ms — matches the
        // detector's baseline/current split exactly.
        let start_time = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        (0..count)
            .map(|i| {
                let ms = if i < count * 3 / 4 {
                    baseline_ms
                } else {
                    current_ms
                };
                PerformanceDataPoint {
                    timestamp: start_time + chrono::Duration::hours(i as i64),
                    execution_time_ms: ms,
                    memory_usage_mb: None,
                    cpu_usage_percent: None,
                    io_operations: None,
                    cache_hit_ratio: None,
                }
            })
            .collect()
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_improvement_is_not_reported_as_regression() {
        // 100ms -> 40ms is a large improvement; it must not surface as a
        // Critical regression (previously .abs() made it one).
        let detector = RegressionDetector::new();
        let data = step_data(100.0, 40.0, 100);

        let result = detector.analyze(&data).unwrap();

        assert!(
            result.metric_regressions.is_empty(),
            "improvement reported as regression: {:?}",
            result.metric_regressions
        );
        assert_ne!(result.status, RegressionStatus::Critical);
        assert_ne!(result.status, RegressionStatus::Significant);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_unsorted_input_detects_same_regression_as_sorted() {
        let detector = RegressionDetector::new();
        let sorted = step_data(100.0, 200.0, 100);
        let mut shuffled = sorted.clone();
        // Deterministic shuffle: reverse then interleave halves.
        shuffled.reverse();
        let (a, b) = shuffled.split_at(50);
        let shuffled: Vec<_> = a
            .iter()
            .zip(b.iter())
            .flat_map(|(x, y)| [x.clone(), y.clone()])
            .collect();

        let from_sorted = detector.analyze(&sorted).unwrap();
        let from_shuffled = detector.analyze(&shuffled).unwrap();

        assert_eq!(from_sorted.status, from_shuffled.status);
        assert_eq!(
            from_sorted.metric_regressions.len(),
            from_shuffled.metric_regressions.len()
        );
        assert_eq!(from_shuffled.status, RegressionStatus::Critical);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_statistical_engine_falls_back_below_detector_minimum() {
        // 10..min_data_points samples: detector says InsufficientData, the
        // engine must fall back to the basic engine instead of returning it.
        let engine = StatisticalRegressionEngine::default();
        let data = step_data(100.0, 300.0, 16);
        let default_config = RegressionDetectionConfig::for_workload(
            &crate::analysis::consolidated_config::WorkloadContext::default(),
        );
        assert!(data.len() < default_config.min_data_points);

        let analysis = engine.analyze(&data).expect("engine returned None");
        assert_ne!(
            analysis.status,
            RegressionStatus::InsufficientData,
            "engine surfaced InsufficientData instead of falling back"
        );
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_basic_regression_improvement_has_no_metric_regressions() {
        let data = step_data(200.0, 50.0, 8);
        let analysis = basic_regression(&data, &RegressionThresholds::default());
        assert_eq!(analysis.status, RegressionStatus::None);
        assert!(analysis.metric_regressions.is_empty());
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_no_regression_detection() {
        let detector = RegressionDetector::new();
        let data = create_test_data(100.0, 0.0, 5.0, 100); // Stable performance

        let result = detector.analyze(&data).unwrap();

        assert_eq!(result.status, RegressionStatus::None);
        assert!(result.metric_regressions.is_empty());
        assert_eq!(result.temporal_analysis.trend, TrendDirection::Stable);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_minor_regression_detection() {
        let detector = RegressionDetector::new();
        let data = create_test_data(100.0, 0.2, 5.0, 100); // Slight degradation

        let result = detector.analyze(&data).unwrap();

        assert_ne!(result.status, RegressionStatus::None);
        assert!(!result.metric_regressions.is_empty());
        assert_eq!(result.temporal_analysis.trend, TrendDirection::Degrading);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_significant_regression_detection() {
        let detector = RegressionDetector::new();
        let data = create_test_data(100.0, 1.0, 5.0, 100); // Clear degradation

        let result = detector.analyze(&data).unwrap();

        assert!(matches!(
            result.status,
            RegressionStatus::Significant | RegressionStatus::Critical
        ));
        assert!(!result.metric_regressions.is_empty());
        assert_eq!(result.temporal_analysis.trend, TrendDirection::Degrading);
        assert!(result.temporal_analysis.trend_strength > 0.5);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_improvement_detection() {
        let detector = RegressionDetector::new();
        let data = create_test_data(200.0, -0.5, 5.0, 100); // Performance improvement

        let result = detector.analyze(&data).unwrap();

        assert_eq!(result.temporal_analysis.trend, TrendDirection::Improving);
        assert!(result.temporal_analysis.trend_strength > 0.3);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_volatile_performance_detection() {
        let detector = RegressionDetector::new();
        let data = create_test_data(100.0, 0.0, 100.0, 100); // Very high variance for clear volatility

        let result = detector.analyze(&data).unwrap();

        assert_eq!(result.temporal_analysis.trend, TrendDirection::Volatile);
        // Anomaly detection may or may not find anomalies in cyclical patterns
        // The important thing is detecting the volatile trend
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_change_point_detection() {
        let detector = RegressionDetector::new();
        let mut data = create_test_data(100.0, 0.0, 5.0, 50);
        let mut step = create_test_data(150.0, 0.0, 5.0, 50); // Step change
        for point in &mut step {
            // create_test_data always starts at the same instant; shift the
            // step batch to come chronologically after the baseline batch.
            point.timestamp += chrono::Duration::hours(50);
        }
        data.extend(step);

        let result = detector.analyze(&data).unwrap();

        assert!(!result.temporal_analysis.change_points.is_empty());
        let change_point = &result.temporal_analysis.change_points[0];
        assert_eq!(change_point.change_type, ChangeType::Degradation);
        assert!(change_point.magnitude > 0.2);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_insufficient_data() {
        let detector = RegressionDetector::new();
        let data = create_test_data(100.0, 0.0, 5.0, 10); // Too few data points

        let result = detector.analyze(&data).unwrap();

        assert_eq!(result.status, RegressionStatus::InsufficientData);
        assert_eq!(result.confidence_level, ConfidenceLevel::Low);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_recommendation_generation() {
        let detector = RegressionDetector::new();
        let data = create_test_data(100.0, 2.0, 5.0, 100); // Strong degradation

        let result = detector.analyze(&data).unwrap();

        assert!(!result.recommendations.is_empty());

        let has_high_priority = result
            .recommendations
            .iter()
            .any(|r| matches!(r.priority, Priority::High | Priority::Critical));
        assert!(has_high_priority);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_correlation_analysis() {
        let detector = RegressionDetector::new();
        let data = create_test_data(100.0, 0.5, 5.0, 100);

        let result = detector.analyze(&data).unwrap();

        // Should detect correlation between execution time and memory usage
        let has_correlation = result
            .statistical_analysis
            .correlations
            .iter()
            .any(|c| !matches!(c.strength, CorrelationStrength::VeryWeak));
        assert!(has_correlation);
    }

    fn basic_point(secs: i64, exec_ms: f64) -> PerformanceDataPoint {
        let start_time = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        PerformanceDataPoint {
            timestamp: start_time + chrono::Duration::seconds(secs),
            execution_time_ms: exec_ms,
            memory_usage_mb: None,
            cpu_usage_percent: None,
            io_operations: None,
            cache_hit_ratio: None,
        }
    }

    #[test]
    fn test_basic_regression_insufficient_data() {
        let engine = BasicRegressionEngine::default();
        let data = vec![basic_point(0, 100.0), basic_point(1, 110.0)];
        assert!(engine.analyze(&data).is_none());
        assert!(engine.analyze(&[]).is_none());
    }

    #[test]
    fn test_basic_regression_upward_trend_degrading() {
        let engine = BasicRegressionEngine::default();
        // Every execution in the second half is slower than all in the first.
        let data: Vec<_> = [100.0, 104.0, 98.0, 101.0, 300.0, 310.0, 295.0, 305.0]
            .into_iter()
            .enumerate()
            .map(|(i, ms)| basic_point(i as i64, ms))
            .collect();
        let analysis = engine.analyze(&data).expect("should produce analysis");
        assert_eq!(analysis.temporal_analysis.trend, TrendDirection::Degrading);
        assert_ne!(analysis.status, RegressionStatus::None);
        assert!(!analysis.metric_regressions.is_empty());
    }

    /// Deterministic log-normal latencies: median 10 ms, sigma 0.8. The last
    /// quarter is multiplied by `slowdown`.
    fn log_normal_data(seed: u64, count: usize, slowdown: f64) -> Vec<PerformanceDataPoint> {
        let mut state = seed;
        let mut uniform = || {
            // SplitMix64
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
        };
        (0..count)
            .map(|i| {
                let radius = (-2.0 * (1.0 - uniform()).ln()).sqrt();
                let normal = radius * (std::f64::consts::TAU * uniform()).cos();
                let factor = if i < count * 3 / 4 { 1.0 } else { slowdown };
                basic_point(i as i64, 10.0 * (0.8 * normal).exp() * factor)
            })
            .collect()
    }

    /// Share of 1,000 generated series that the engine reports as regressed.
    fn regression_rate(engine: &dyn RegressionEngine, count: usize, slowdown: f64) -> f64 {
        const TRIALS: u64 = 1_000;
        let flagged = (0..TRIALS)
            .filter(|trial| {
                // Spread the seeds so that the SplitMix64 streams do not overlap.
                let seed = trial.wrapping_mul(0xD134_2543_DE82_EF95);
                let analysis = engine
                    .analyze(&log_normal_data(seed, count, slowdown))
                    .expect("enough data");
                assert_eq!(
                    analysis.metric_regressions.is_empty(),
                    analysis.status == RegressionStatus::None
                );
                analysis.status != RegressionStatus::None
            })
            .count();
        flagged as f64 / TRIALS as f64
    }

    #[test]
    fn test_stationary_data_is_rarely_a_regression() {
        let engines: [Box<dyn RegressionEngine>; 2] = [
            default_regression_engine(),
            Box::new(BasicRegressionEngine::default()),
        ];
        for engine in &engines {
            for count in [4, 8, 10, 15, 20, 29, 40, 100, 400] {
                let rate = regression_rate(engine.as_ref(), count, 1.0);
                // About 4% expected with two splits; the rest is sampling noise.
                assert!(rate <= 0.06, "{count} executions: {rate} flagged");
            }
        }
    }

    #[test]
    fn test_late_slowdown_is_detected_in_small_groups() {
        // The slowdown starts in the last quarter, so half of the second half
        // is still fast.
        for (count, slowdown, minimum) in [(10, 5.0, 0.5), (20, 2.5, 0.45), (29, 2.5, 0.65)] {
            for engine in [
                default_regression_engine(),
                Box::new(BasicRegressionEngine::default()),
            ] {
                let rate = regression_rate(engine.as_ref(), count, slowdown);
                assert!(
                    rate >= minimum,
                    "{count} executions, {slowdown}x: {rate} detected"
                );
            }
        }
    }

    #[test]
    fn test_late_slowdown_with_little_noise_is_always_detected() {
        for count in 10..30 {
            let start = count * 3 / 4;
            let data: Vec<_> = (0..count)
                .map(|i| {
                    let base = if i < start { 100.0 } else { 250.0 };
                    basic_point(i as i64, base + (i * 7 % 11) as f64)
                })
                .collect();
            let analysis = basic_regression(&data, &RegressionThresholds::default());
            assert_eq!(analysis.status, RegressionStatus::Critical, "{count}");
            assert_eq!(
                analysis.metric_regressions[0].regression_start,
                Some(data[start].timestamp)
            );
        }
    }

    #[test]
    fn test_real_slowdown_is_still_detected_in_noisy_data() {
        let engine = default_regression_engine();
        for (count, minimum) in [(40, 0.75), (100, 0.9), (400, 0.99)] {
            let rate = regression_rate(engine.as_ref(), count, 2.5);
            assert!(rate >= minimum, "{count} executions: {rate} detected");
        }
    }

    #[test]
    fn test_one_slow_execution_is_not_a_regression() {
        // The mean of the last quarter is about 16x the baseline mean.
        let mut data: Vec<_> = (0..40)
            .map(|i| basic_point(i, 100.0 + (i % 7) as f64))
            .collect();
        data[35].execution_time_ms = 15_000.0;
        let analysis = default_regression_engine().analyze(&data).unwrap();
        assert_eq!(analysis.status, RegressionStatus::None);
        assert!(analysis.metric_regressions.is_empty());
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_anomalies_carry_the_median_as_expected_value() {
        let mut data: Vec<_> = (0..40)
            .map(|i| basic_point(i, 100.0 + (i % 5) as f64))
            .collect();
        data[10].execution_time_ms = 900.0;
        data[20].execution_time_ms = 1.0;
        let anomalies = RegressionDetector::new()
            .analyze(&data)
            .unwrap()
            .statistical_analysis
            .anomalies;
        let found: Vec<_> = anomalies
            .iter()
            .map(|a| (a.actual_value, a.expected_value))
            .collect();
        assert_eq!(found, [(900.0, 102.0), (1.0, 102.0)]);
    }

    #[test]
    fn test_mann_whitney_p_value() {
        // Reference value computed separately with `math.erfc` in Python.
        let a: Vec<f64> = (1..=10).map(f64::from).collect();
        let b: Vec<f64> = (6..=15).map(f64::from).collect();
        let p = mann_whitney_p_value(&a, &b);
        assert!((p - mann_whitney_p_value(&b, &a)).abs() < 1e-12);
        assert!((p - 0.005_075_392).abs() < 1e-5, "p = {p}");

        assert_eq!(mann_whitney_p_value(&[5.0; 6], &[5.0; 6]), 1.0);
        assert_eq!(mann_whitney_p_value(&[], &a), 1.0);
        // Complete separation of 3 + 3 values is not enough evidence.
        assert!(mann_whitney_p_value(&[1.0, 2.0, 3.0], &[7.0, 8.0, 9.0]) > 0.05);
        assert!(mann_whitney_p_value(&[1.0, 2.0, 3.0, 4.0], &[6.0, 7.0, 8.0, 9.0]) < 0.05);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_one_step_gives_one_change_point() {
        let data: Vec<_> = (0..100)
            .map(|i| {
                let base = if i < 50 { 100.0 } else { 200.0 };
                basic_point(i, base + (i % 5) as f64)
            })
            .collect();
        let result = RegressionDetector::new().analyze(&data).unwrap();
        let change_points = &result.temporal_analysis.change_points;
        assert_eq!(change_points.len(), 1, "{change_points:?}");
        assert_eq!(change_points[0].timestamp, data[50].timestamp);
        assert_eq!(change_points[0].change_type, ChangeType::Degradation);
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_change_points_with_zero_baseline_are_finite() {
        let data: Vec<_> = (0..100)
            .map(|i| basic_point(i, if i < 50 { 0.0 } else { 20.0 }))
            .collect();
        let result = RegressionDetector::new().analyze(&data).unwrap();
        for change_point in &result.temporal_analysis.change_points {
            assert!(change_point.magnitude.is_finite());
        }
    }

    #[test]
    fn test_basic_regression_stable_no_regression() {
        let data = vec![
            basic_point(0, 100.0),
            basic_point(1, 101.0),
            basic_point(2, 100.0),
        ];
        let analysis = basic_regression(&data, &RegressionThresholds::default());
        assert_eq!(analysis.status, RegressionStatus::None);
        assert_eq!(analysis.temporal_analysis.trend, TrendDirection::Stable);
    }

    #[test]
    fn test_basic_regression_empty_input() {
        let analysis = basic_regression(&[], &RegressionThresholds::default());
        assert_eq!(analysis.status, RegressionStatus::InsufficientData);
        assert!(analysis.metric_regressions.is_empty());
        assert_eq!(analysis.confidence_level, ConfidenceLevel::Low);
    }

    #[test]
    fn test_basic_regression_single_point() {
        let data = vec![basic_point(0, 42.0)];
        let analysis = basic_regression(&data, &RegressionThresholds::default());
        assert_eq!(analysis.status, RegressionStatus::None);
        assert!(analysis.metric_regressions.is_empty());
        assert_eq!(analysis.temporal_analysis.trend, TrendDirection::Stable);
        assert!(analysis.temporal_analysis.trend_strength.is_finite());
        assert!(analysis.statistical_analysis.distribution.mean.is_finite());
        assert!(
            analysis
                .statistical_analysis
                .distribution
                .std_dev
                .is_finite()
        );
    }

    #[cfg(feature = "regression-analysis")]
    #[test]
    fn test_detector_min_data_points_zero_does_not_panic() {
        let mut config = RegressionDetectionConfig::for_workload(
            &crate::analysis::consolidated_config::WorkloadContext::default(),
        );
        config.min_data_points = 0;
        let detector = RegressionDetector::with_config(&config);

        let empty_res = detector.analyze(&[]).unwrap();
        assert_eq!(empty_res.status, RegressionStatus::InsufficientData);

        let single_res = detector.analyze(&[basic_point(0, 10.0)]).unwrap();
        assert_eq!(single_res.status, RegressionStatus::InsufficientData);

        // Two zero-duration points should also run without NaN/Inf or panics.
        let pair_res = detector
            .analyze(&[basic_point(0, 0.0), basic_point(1, 0.0)])
            .unwrap();
        assert_eq!(pair_res.temporal_analysis.trend, TrendDirection::Stable);
    }
}
