use crate::data_provider::DataProvider;
use crate::helpers;
use crate::parts_collector::{PartsCollector, parts_to_ruby_array};
use fixed_decimal::{Decimal, SignedRoundingMode, UnsignedRoundingMode};
use icu::decimal::options::{DecimalFormatterOptions, GroupingStrategy};
use icu::decimal::parts as decimal_parts;
use icu::decimal::{DecimalFormatter, DecimalFormatterPreferences};
use icu::experimental::dimension::currency::CurrencyType;
use icu::experimental::dimension::currency::formatter::{
    CurrencyFormatter, CurrencyFormatterPreferences,
};
use icu::experimental::dimension::currency::options::CurrencyFormatterOptions;
use icu::experimental::dimension::percent::formatter::{
    PercentFormatter, PercentFormatterPreferences,
};
use icu::experimental::dimension::percent::options::PercentFormatterOptions;
use icu_provider::buf::AsDeserializingBufferProvider;
use icu4x_macros::RubySymbol;
use magnus::{Error, RArray, RHash, RModule, Ruby, TryConvert, Value, function, method, prelude::*};
use writeable::{Part, Writeable};

/// The style of number formatting
#[derive(Clone, Copy, PartialEq, Eq, RubySymbol)]
enum Style {
    Decimal,
    Percent,
    Currency,
}

/// Rounding mode for number formatting
#[derive(Clone, Copy, PartialEq, Eq, Default, RubySymbol)]
enum RoundingMode {
    Ceil,
    Floor,
    Expand,
    Trunc,
    HalfCeil,
    HalfFloor,
    #[default]
    HalfExpand,
    HalfTrunc,
    HalfEven,
}

impl RoundingMode {
    fn to_signed_rounding_mode(self) -> SignedRoundingMode {
        match self {
            RoundingMode::Ceil => SignedRoundingMode::Ceil,
            RoundingMode::Floor => SignedRoundingMode::Floor,
            RoundingMode::Expand => SignedRoundingMode::Unsigned(UnsignedRoundingMode::Expand),
            RoundingMode::Trunc => SignedRoundingMode::Unsigned(UnsignedRoundingMode::Trunc),
            RoundingMode::HalfCeil => SignedRoundingMode::HalfCeil,
            RoundingMode::HalfFloor => SignedRoundingMode::HalfFloor,
            RoundingMode::HalfExpand => {
                SignedRoundingMode::Unsigned(UnsignedRoundingMode::HalfExpand)
            }
            RoundingMode::HalfTrunc => {
                SignedRoundingMode::Unsigned(UnsignedRoundingMode::HalfTrunc)
            }
            RoundingMode::HalfEven => SignedRoundingMode::Unsigned(UnsignedRoundingMode::HalfEven),
        }
    }
}

/// Internal formatter storage
enum FormatterKind {
    Decimal(DecimalFormatter),
    Percent(PercentFormatter<DecimalFormatter>),
    Currency(CurrencyFormatter<DecimalFormatter>),
}

/// Convert ICU4X decimal Part to Ruby symbol name
fn part_to_symbol_name(part: &Part) -> &'static str {
    if *part == decimal_parts::INTEGER {
        "integer"
    } else if *part == decimal_parts::FRACTION {
        "fraction"
    } else if *part == decimal_parts::DECIMAL {
        "decimal"
    } else if *part == decimal_parts::GROUP {
        "group"
    } else if *part == decimal_parts::MINUS_SIGN {
        "minus_sign"
    } else if *part == decimal_parts::PLUS_SIGN {
        "plus_sign"
    } else if part.category == "currency" {
        "currency"
    } else if part.category == "percent" {
        "percent_sign"
    } else {
        "literal"
    }
}

/// Ruby wrapper for ICU4X number formatters
#[magnus::wrap(class = "ICU4X::NumberFormat", free_immediately, size)]
pub struct NumberFormat {
    inner: FormatterKind,
    locale_str: String,
    style: Style,
    use_grouping: bool,
    currency_code: Option<String>,
    minimum_integer_digits: Option<i16>,
    minimum_fraction_digits: Option<i16>,
    maximum_fraction_digits: Option<i16>,
    rounding_mode: RoundingMode,
}

// SAFETY: This type is marked as Send to allow Ruby to move it between threads.
//
// Thread safety is guaranteed by Ruby's Global VM Lock (GVL):
// - All Ruby method calls are serialized by the GVL
// - Only one thread can execute Ruby code at a time
// - The underlying ICU4X types are only accessed through Ruby method calls
//
// WARNING: This safety guarantee does NOT hold if:
// - The GVL is released via `rb_thread_call_without_gvl`
// - Using threading libraries that bypass the GVL
//
// In such cases, concurrent access to this type would be unsafe.
unsafe impl Send for NumberFormat {}

impl NumberFormat {
    /// Create a new NumberFormat instance
    ///
    /// # Arguments
    /// * `locale` - A Locale instance
    /// * `provider:` - A DataProvider instance
    /// * `style:` - :decimal (default), :percent, or :currency
    /// * `currency:` - Currency code (required for style: :currency)
    /// * `use_grouping:` - Whether to use grouping separators (default: true)
    fn new(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        // Parse arguments: (locale, **kwargs)
        let (icu_locale, locale_str) = helpers::extract_locale(ruby, args)?;

        // Get kwargs (optional)
        let kwargs: RHash = if args.len() > 1 {
            TryConvert::try_convert(args[1])?
        } else {
            ruby.hash_new()
        };

        // Resolve provider: use explicit or fall back to default
        let resolved_provider = helpers::resolve_provider(ruby, &kwargs)?;

        // Extract style option (default: :decimal)
        let style = helpers::extract_symbol(ruby, &kwargs, "style", Style::from_ruby_symbol)?
            .unwrap_or(Style::Decimal);

        // Extract currency option (required for currency style)
        let currency_str: Option<String> =
            kwargs.lookup::<_, Option<String>>(ruby.to_symbol("currency"))?;

        if style == Style::Currency && currency_str.is_none() {
            return Err(Error::new(
                ruby.exception_arg_error(),
                "currency is required when style is :currency",
            ));
        }

        // Extract use_grouping option (default: true)
        let use_grouping: bool = kwargs
            .lookup::<_, Option<bool>>(ruby.to_symbol("use_grouping"))?
            .unwrap_or(true);

        // Extract digit options
        let minimum_integer_digits: Option<i16> =
            Self::extract_digit_option(ruby, &kwargs, "minimum_integer_digits")?;
        let minimum_fraction_digits: Option<i16> =
            Self::extract_digit_option(ruby, &kwargs, "minimum_fraction_digits")?;
        let maximum_fraction_digits: Option<i16> =
            Self::extract_digit_option(ruby, &kwargs, "maximum_fraction_digits")?;

        // Extract rounding_mode option (default: :half_expand)
        let rounding_mode = helpers::extract_symbol(
            ruby,
            &kwargs,
            "rounding_mode",
            RoundingMode::from_ruby_symbol,
        )?;

        // ICU4X always applies the fraction digits and rounding of the currency,
        // so these options could not be honored.
        if style == Style::Currency {
            let unsupported = [
                ("minimum_fraction_digits", minimum_fraction_digits.is_some()),
                ("maximum_fraction_digits", maximum_fraction_digits.is_some()),
                ("rounding_mode", rounding_mode.is_some()),
            ];
            if let Some((name, _)) = unsupported.iter().find(|(_, given)| *given) {
                return Err(Error::new(
                    ruby.exception_arg_error(),
                    format!("{} is not supported when style is :currency", name),
                ));
            }
        }
        let rounding_mode = rounding_mode.unwrap_or_default();

        // Get the error exception class
        let error_class = helpers::get_exception_class(ruby, "ICU4X::Error");

        // Get the DataProvider
        let dp: &DataProvider = TryConvert::try_convert(resolved_provider).map_err(|_| {
            Error::new(
                ruby.exception_type_error(),
                "provider must be a DataProvider",
            )
        })?;

        // Build decimal formatter options
        let mut decimal_options = DecimalFormatterOptions::default();
        decimal_options.grouping_strategy = Some(if use_grouping {
            GroupingStrategy::Auto
        } else {
            GroupingStrategy::Never
        });

        // Create formatter based on style
        let inner = match style {
            Style::Decimal => {
                let prefs: DecimalFormatterPreferences = (&icu_locale).into();
                let formatter = DecimalFormatter::try_new_unstable(
                    &dp.inner.as_deserializing(),
                    prefs,
                    decimal_options,
                )
                .map_err(|e| {
                    Error::new(error_class, format!("Failed to create NumberFormat: {}", e))
                })?;
                FormatterKind::Decimal(formatter)
            }
            Style::Percent => {
                let prefs: PercentFormatterPreferences = (&icu_locale).into();
                let percent_options = PercentFormatterOptions::default();
                let formatter = PercentFormatter::try_new_unstable(
                    &dp.inner.as_deserializing(),
                    prefs,
                    percent_options,
                )
                .map_err(|e| {
                    Error::new(error_class, format!("Failed to create NumberFormat: {}", e))
                })?;
                FormatterKind::Percent(formatter)
            }
            Style::Currency => {
                let currency = currency_str.as_ref().unwrap();
                let currency_code = CurrencyType::try_from_str(currency).map_err(|_| {
                    Error::new(
                        ruby.exception_arg_error(),
                        format!(
                            "currency must be a valid 3-letter ISO 4217 code, got: {}",
                            currency
                        ),
                    )
                })?;
                let prefs: CurrencyFormatterPreferences = (&icu_locale).into();
                let currency_options = CurrencyFormatterOptions::default();
                let formatter = CurrencyFormatter::try_new_symbol_unstable(
                    &dp.inner.as_deserializing(),
                    prefs,
                    currency_code,
                    currency_options,
                )
                .map_err(|e| {
                    Error::new(error_class, format!("Failed to create NumberFormat: {}", e))
                })?;
                FormatterKind::Currency(formatter)
            }
        };

        Ok(Self {
            inner,
            locale_str,
            style,
            use_grouping,
            currency_code: currency_str,
            minimum_integer_digits,
            minimum_fraction_digits,
            maximum_fraction_digits,
            rounding_mode,
        })
    }

    /// Extract a digit option from kwargs with validation
    fn extract_digit_option(ruby: &Ruby, kwargs: &RHash, name: &str) -> Result<Option<i16>, Error> {
        let value: Option<i64> = kwargs.lookup::<_, Option<i64>>(ruby.to_symbol(name))?;
        match value {
            Some(v) if v < 0 => Err(Error::new(
                ruby.exception_arg_error(),
                format!("{} must be non-negative", name),
            )),
            Some(v) if v > i16::MAX as i64 => Err(Error::new(
                ruby.exception_arg_error(),
                format!("{} is too large (max {})", name, i16::MAX),
            )),
            Some(v) => Ok(Some(v as i16)),
            None => Ok(None),
        }
    }

    /// Format a number
    ///
    /// # Arguments
    /// * `number` - An integer, float, or BigDecimal
    ///
    /// # Returns
    /// A formatted string
    fn format(&self, number: Value) -> Result<String, Error> {
        let ruby = Ruby::get().expect("Ruby runtime should be available");
        let decimal = self.prepare_decimal(&ruby, number)?;

        let formatted = match &self.inner {
            FormatterKind::Decimal(formatter) => formatter.format(&decimal).to_string(),
            FormatterKind::Percent(formatter) => formatter.format(&decimal).to_string(),
            FormatterKind::Currency(formatter) => {
                formatter.format_fixed_decimal(&decimal).to_string()
            }
        };
        Ok(formatted)
    }

    /// Format a number and return an array of FormattedPart
    ///
    /// # Arguments
    /// * `number` - An integer, float, or BigDecimal
    ///
    /// # Returns
    /// An array of FormattedPart objects with :type and :value
    fn format_to_parts(&self, number: Value) -> Result<RArray, Error> {
        let ruby = Ruby::get().expect("Ruby runtime should be available");
        let decimal = self.prepare_decimal(&ruby, number)?;

        let mut collector = PartsCollector::new();
        match &self.inner {
            FormatterKind::Decimal(formatter) => {
                formatter
                    .format(&decimal)
                    .write_to_parts(&mut collector)
                    .map_err(|e| Error::new(ruby.exception_runtime_error(), format!("{}", e)))?;
            }
            FormatterKind::Percent(formatter) => {
                formatter
                    .format(&decimal)
                    .write_to_parts(&mut collector)
                    .map_err(|e| Error::new(ruby.exception_runtime_error(), format!("{}", e)))?;
            }
            FormatterKind::Currency(formatter) => {
                formatter
                    .format_fixed_decimal(&decimal)
                    .write_to_parts(&mut collector)
                    .map_err(|e| Error::new(ruby.exception_runtime_error(), format!("{}", e)))?;
            }
        }

        parts_to_ruby_array(&ruby, collector, part_to_symbol_name)
    }

    /// Prepare a Ruby number for formatting.
    ///
    /// Converts to Decimal, adjusts for percent style, and applies digit options.
    fn prepare_decimal(&self, ruby: &Ruby, number: Value) -> Result<Decimal, Error> {
        let mut decimal = Self::convert_to_decimal(ruby, number)?;

        // For percent style, multiply by 100 (same as Intl.NumberFormat)
        if self.style == Style::Percent {
            decimal.multiply_pow10(2);
            decimal.trim_start();
        }

        // Apply digit options (order matters: round first, then pad)
        if let Some(max) = self.maximum_fraction_digits {
            decimal.round_with_mode(-max, self.rounding_mode.to_signed_rounding_mode());
        }
        if let Some(min) = self.minimum_fraction_digits {
            decimal.pad_end(-min);
        }
        if let Some(min) = self.minimum_integer_digits {
            decimal.pad_start(min);
        }

        Ok(decimal)
    }

    /// Convert Ruby number to Decimal
    fn convert_to_decimal(ruby: &Ruby, number: Value) -> Result<Decimal, Error> {
        if number.is_kind_of(ruby.class_float()) {
            let f: f64 = TryConvert::try_convert(number)?;
            let s = format!("{}", f);
            s.parse::<Decimal>().map_err(|e| {
                Error::new(
                    ruby.exception_arg_error(),
                    format!("Failed to convert {} to Decimal: {}", f, e),
                )
            })
        } else if number.is_kind_of(ruby.class_integer()) {
            let n: i64 = TryConvert::try_convert(number)?;
            Ok(Decimal::from(n))
        } else if Self::is_big_decimal(ruby, number) {
            // Call to_s("F") to get fixed-point format string
            let s: String = number.funcall("to_s", ("F",))?;
            s.parse::<Decimal>().map_err(|e| {
                Error::new(
                    ruby.exception_arg_error(),
                    format!("Failed to convert BigDecimal to Decimal: {}", e),
                )
            })
        } else {
            Err(Error::new(
                ruby.exception_type_error(),
                "number must be an Integer, Float, or BigDecimal",
            ))
        }
    }

    /// Check if value is a BigDecimal
    fn is_big_decimal(ruby: &Ruby, value: Value) -> bool {
        if let Ok(bigdecimal_class) = ruby.eval::<Value>("BigDecimal") {
            if let Ok(class) = magnus::RClass::try_convert(bigdecimal_class) {
                return value.is_kind_of(class);
            }
        }
        false
    }

    /// Get the resolved options
    ///
    /// # Returns
    /// A hash with :locale, :style, :use_grouping, and optionally :currency and digit options
    fn resolved_options(&self) -> Result<RHash, Error> {
        let ruby = Ruby::get().expect("Ruby runtime should be available");
        let hash = ruby.hash_new();
        hash.aset(ruby.to_symbol("locale"), self.locale_str.as_str())?;
        let style_sym = match self.style {
            Style::Decimal => ruby.to_symbol("decimal"),
            Style::Percent => ruby.to_symbol("percent"),
            Style::Currency => ruby.to_symbol("currency"),
        };
        hash.aset(ruby.to_symbol("style"), style_sym)?;
        hash.aset(ruby.to_symbol("use_grouping"), self.use_grouping)?;
        if let Some(ref currency) = self.currency_code {
            hash.aset(ruby.to_symbol("currency"), currency.as_str())?;
        }
        if let Some(v) = self.minimum_integer_digits {
            hash.aset(ruby.to_symbol("minimum_integer_digits"), v)?;
        }
        if let Some(v) = self.minimum_fraction_digits {
            hash.aset(ruby.to_symbol("minimum_fraction_digits"), v)?;
        }
        if let Some(v) = self.maximum_fraction_digits {
            hash.aset(ruby.to_symbol("maximum_fraction_digits"), v)?;
            hash.aset(
                ruby.to_symbol("rounding_mode"),
                ruby.to_symbol(self.rounding_mode.to_symbol_name()),
            )?;
        }
        Ok(hash)
    }
}

pub fn init(ruby: &Ruby, module: &RModule) -> Result<(), Error> {
    let class = module.define_class("NumberFormat", ruby.class_object())?;
    class.define_singleton_method("new", function!(NumberFormat::new, -1))?;
    class.define_method("format", method!(NumberFormat::format, 1))?;
    class.define_method(
        "format_to_parts",
        method!(NumberFormat::format_to_parts, 1),
    )?;
    class.define_method(
        "resolved_options",
        method!(NumberFormat::resolved_options, 0),
    )?;
    Ok(())
}
