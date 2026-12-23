# Worksheet function coverage

Inventory of the Excel 365 worksheet functions (by category of the Excel function reference) against the vastgrid registry. Generated from `vg_fn::default_registry()` plus the special forms `vg-formula` evaluates itself (`IF`, `LET`, `LAMBDA`, ...).

* **implemented**: registered in `vg-fn`.
* **evaluator**: a special form evaluated by `vg-formula` because it needs lazy or lambda arguments (`crates/vg-formula/src/lambda.rs`).
* **missing**: not implemented yet; see the note for what is needed.
* **unsupported by design**: needs a service, add-in, data type or feature vastgrid does not have (network, OLAP cubes, pivot tables, ...); the formula parses and evaluates to `#NAME?`.

Totals: 479 implemented, 17 evaluator special forms, 6 missing, 21 unsupported by design (523 functions).

## Newer-function prefix in XLSX

Functions Excel stores with a future-function prefix (`_xlfn.`, or `_xlfn._xlws.` for `FILTER`/`SORT`) are listed in `crates/vg-xlsx/src/shift.rs` (`XLFN`). `restore_xlfn` adds the prefix when saving and `strip_xlfn` removes it when loading. Every function added in Excel 2010 or later that vastgrid implements is in that table (cross-checked by hand for this inventory: every `vg-fn` function with a `file_name` is in the table, and vice versa; the one deliberate exception is `ISO.CEILING`, which Excel writes without a prefix).

## Inventory

### Compatibility

| Function | Status | Note |
|---|---|---|
| `BETADIST` | implemented |  |
| `BETAINV` | implemented |  |
| `BINOMDIST` | implemented |  |
| `CHIDIST` | implemented |  |
| `CHIINV` | implemented |  |
| `CHITEST` | implemented |  |
| `CONFIDENCE` | implemented |  |
| `COVAR` | implemented |  |
| `CRITBINOM` | implemented |  |
| `EXPONDIST` | implemented |  |
| `FDIST` | implemented |  |
| `FINV` | implemented |  |
| `FTEST` | implemented |  |
| `GAMMADIST` | implemented |  |
| `GAMMAINV` | implemented |  |
| `HYPGEOMDIST` | implemented |  |
| `LOGINV` | implemented |  |
| `LOGNORMDIST` | implemented |  |
| `MODE` | implemented |  |
| `NEGBINOMDIST` | implemented |  |
| `NORMDIST` | implemented |  |
| `NORMINV` | implemented |  |
| `NORMSDIST` | implemented |  |
| `NORMSINV` | implemented |  |
| `PERCENTILE` | implemented |  |
| `PERCENTRANK` | implemented |  |
| `POISSON` | implemented |  |
| `QUARTILE` | implemented |  |
| `RANK` | implemented |  |
| `STDEV` | implemented |  |
| `STDEVP` | implemented |  |
| `TDIST` | implemented |  |
| `TINV` | implemented |  |
| `TTEST` | implemented |  |
| `VAR` | implemented |  |
| `VARP` | implemented |  |
| `WEIBULL` | implemented |  |
| `ZTEST` | implemented |  |

### Cube

| Function | Status | Note |
|---|---|---|
| `CUBEKPIMEMBER` | unsupported by design | OLAP cubes |
| `CUBEMEMBER` | unsupported by design | OLAP cubes |
| `CUBEMEMBERPROPERTY` | unsupported by design | OLAP cubes |
| `CUBERANKEDMEMBER` | unsupported by design | OLAP cubes |
| `CUBESET` | unsupported by design | OLAP cubes |
| `CUBESETCOUNT` | unsupported by design | OLAP cubes |
| `CUBEVALUE` | unsupported by design | OLAP cubes |

### Database

| Function | Status | Note |
|---|---|---|
| `DAVERAGE` | implemented |  |
| `DCOUNT` | implemented |  |
| `DCOUNTA` | implemented |  |
| `DGET` | implemented |  |
| `DMAX` | implemented |  |
| `DMIN` | implemented |  |
| `DPRODUCT` | implemented |  |
| `DSTDEV` | implemented |  |
| `DSTDEVP` | implemented |  |
| `DSUM` | implemented |  |
| `DVAR` | implemented |  |
| `DVARP` | implemented |  |

### Date and time

| Function | Status | Note |
|---|---|---|
| `DATE` | implemented |  |
| `DATEDIF` | implemented |  |
| `DATEVALUE` | implemented |  |
| `DAY` | implemented |  |
| `DAYS` | implemented |  |
| `DAYS360` | implemented |  |
| `EDATE` | implemented |  |
| `EOMONTH` | implemented |  |
| `HOUR` | implemented |  |
| `ISOWEEKNUM` | implemented |  |
| `MINUTE` | implemented |  |
| `MONTH` | implemented |  |
| `NETWORKDAYS` | implemented |  |
| `NETWORKDAYS.INTL` | implemented |  |
| `NOW` | implemented |  |
| `SECOND` | implemented |  |
| `TIME` | implemented |  |
| `TIMEVALUE` | implemented |  |
| `TODAY` | implemented |  |
| `WEEKDAY` | implemented |  |
| `WEEKNUM` | implemented |  |
| `WORKDAY` | implemented |  |
| `WORKDAY.INTL` | implemented |  |
| `YEAR` | implemented |  |
| `YEARFRAC` | implemented |  |

### Engineering

| Function | Status | Note |
|---|---|---|
| `BESSELI` | implemented |  |
| `BESSELJ` | implemented |  |
| `BESSELK` | implemented |  |
| `BESSELY` | implemented |  |
| `BIN2DEC` | implemented |  |
| `BIN2HEX` | implemented |  |
| `BIN2OCT` | implemented |  |
| `BITAND` | implemented |  |
| `BITLSHIFT` | implemented |  |
| `BITOR` | implemented |  |
| `BITRSHIFT` | implemented |  |
| `BITXOR` | implemented |  |
| `COMPLEX` | implemented |  |
| `CONVERT` | implemented |  |
| `DEC2BIN` | implemented |  |
| `DEC2HEX` | implemented |  |
| `DEC2OCT` | implemented |  |
| `DELTA` | implemented |  |
| `ERF` | implemented |  |
| `ERF.PRECISE` | implemented |  |
| `ERFC` | implemented |  |
| `ERFC.PRECISE` | implemented |  |
| `GESTEP` | implemented |  |
| `HEX2BIN` | implemented |  |
| `HEX2DEC` | implemented |  |
| `HEX2OCT` | implemented |  |
| `IMABS` | implemented |  |
| `IMAGINARY` | implemented |  |
| `IMARGUMENT` | implemented |  |
| `IMCONJUGATE` | implemented |  |
| `IMCOS` | implemented |  |
| `IMCOSH` | implemented |  |
| `IMCOT` | implemented |  |
| `IMCSC` | implemented |  |
| `IMCSCH` | implemented |  |
| `IMDIV` | implemented |  |
| `IMEXP` | implemented |  |
| `IMLN` | implemented |  |
| `IMLOG10` | implemented |  |
| `IMLOG2` | implemented |  |
| `IMPOWER` | implemented |  |
| `IMPRODUCT` | implemented |  |
| `IMREAL` | implemented |  |
| `IMSEC` | implemented |  |
| `IMSECH` | implemented |  |
| `IMSIN` | implemented |  |
| `IMSINH` | implemented |  |
| `IMSQRT` | implemented |  |
| `IMSUB` | implemented |  |
| `IMSUM` | implemented |  |
| `IMTAN` | implemented |  |
| `OCT2BIN` | implemented |  |
| `OCT2DEC` | implemented |  |
| `OCT2HEX` | implemented |  |

### Financial

| Function | Status | Note |
|---|---|---|
| `ACCRINT` | implemented |  |
| `ACCRINTM` | implemented |  |
| `AMORDEGRC` | **missing** | Not shipped: the published algorithm (coefficient 1.5/2/2.5, per-period rounding to integers) gives 776 for the Excel documentation example, which says 775, and no rounding variant that reproduces 775 could be checked against another documented case. |
| `AMORLINC` | implemented |  |
| `COUPDAYBS` | implemented |  |
| `COUPDAYS` | implemented |  |
| `COUPDAYSNC` | implemented |  |
| `COUPNCD` | implemented |  |
| `COUPNUM` | implemented |  |
| `COUPPCD` | implemented |  |
| `CUMIPMT` | implemented |  |
| `CUMPRINC` | implemented |  |
| `DB` | implemented |  |
| `DDB` | implemented |  |
| `DISC` | implemented |  |
| `DOLLARDE` | implemented |  |
| `DOLLARFR` | implemented |  |
| `DURATION` | implemented |  |
| `EFFECT` | implemented |  |
| `FV` | implemented |  |
| `FVSCHEDULE` | implemented |  |
| `INTRATE` | implemented |  |
| `IPMT` | implemented |  |
| `IRR` | implemented |  |
| `ISPMT` | implemented |  |
| `MDURATION` | implemented |  |
| `MIRR` | implemented |  |
| `NOMINAL` | implemented |  |
| `NPER` | implemented |  |
| `NPV` | implemented |  |
| `ODDFPRICE` | implemented |  |
| `ODDFYIELD` | implemented |  |
| `ODDLPRICE` | implemented |  |
| `ODDLYIELD` | implemented |  |
| `PDURATION` | implemented |  |
| `PMT` | implemented |  |
| `PPMT` | implemented |  |
| `PRICE` | implemented |  |
| `PRICEDISC` | implemented |  |
| `PRICEMAT` | implemented |  |
| `PV` | implemented |  |
| `RATE` | implemented |  |
| `RECEIVED` | implemented |  |
| `RRI` | implemented |  |
| `SLN` | implemented |  |
| `SYD` | implemented |  |
| `TBILLEQ` | implemented |  |
| `TBILLPRICE` | implemented |  |
| `TBILLYIELD` | implemented |  |
| `VDB` | implemented |  |
| `XIRR` | implemented |  |
| `XNPV` | implemented |  |
| `YIELD` | implemented |  |
| `YIELDDISC` | implemented |  |
| `YIELDMAT` | implemented |  |

### Information

| Function | Status | Note |
|---|---|---|
| `CELL` | implemented |  |
| `ERROR.TYPE` | implemented |  |
| `INFO` | implemented |  |
| `ISBLANK` | implemented |  |
| `ISERR` | implemented |  |
| `ISERROR` | implemented |  |
| `ISEVEN` | implemented |  |
| `ISFORMULA` | implemented |  |
| `ISLOGICAL` | implemented |  |
| `ISNA` | implemented |  |
| `ISNONTEXT` | implemented |  |
| `ISNUMBER` | implemented |  |
| `ISODD` | implemented |  |
| `ISOMITTED` | evaluator |  |
| `ISREF` | implemented |  |
| `ISTEXT` | implemented |  |
| `N` | implemented |  |
| `NA` | implemented |  |
| `SHEET` | implemented |  |
| `SHEETS` | implemented |  |
| `TYPE` | implemented |  |

### Logical

| Function | Status | Note |
|---|---|---|
| `AND` | implemented |  |
| `BYCOL` | evaluator |  |
| `BYROW` | evaluator |  |
| `FALSE` | implemented |  |
| `IF` | evaluator |  |
| `IFERROR` | evaluator |  |
| `IFNA` | evaluator |  |
| `IFS` | evaluator |  |
| `LAMBDA` | evaluator |  |
| `LET` | evaluator |  |
| `MAKEARRAY` | evaluator |  |
| `MAP` | evaluator |  |
| `NOT` | implemented |  |
| `OR` | implemented |  |
| `REDUCE` | evaluator |  |
| `SCAN` | evaluator |  |
| `SWITCH` | evaluator |  |
| `TRUE` | implemented |  |
| `XOR` | implemented |  |

### Lookup and reference

| Function | Status | Note |
|---|---|---|
| `ADDRESS` | implemented |  |
| `AREAS` | implemented |  |
| `CHOOSE` | evaluator |  |
| `CHOOSECOLS` | implemented |  |
| `CHOOSEROWS` | implemented |  |
| `COLUMN` | implemented |  |
| `COLUMNS` | implemented |  |
| `DROP` | implemented |  |
| `EXPAND` | implemented |  |
| `FILTER` | implemented |  |
| `FORMULATEXT` | implemented |  |
| `GETPIVOTDATA` | unsupported by design | needs pivot tables |
| `GROUPBY` | evaluator | `crates/vg-formula/src/groupby.rs`; functions passed by name are saved as `_xleta.SUM`. |
| `HLOOKUP` | implemented |  |
| `HSTACK` | implemented |  |
| `HYPERLINK` | implemented |  |
| `INDEX` | implemented |  |
| `INDIRECT` | implemented |  |
| `LOOKUP` | implemented |  |
| `MATCH` | implemented |  |
| `OFFSET` | implemented |  |
| `PIVOTBY` | evaluator | `crates/vg-formula/src/groupby.rs`; `relative_to` for `PERCENTOF`. |
| `ROW` | implemented |  |
| `ROWS` | implemented |  |
| `RTD` | unsupported by design | real-time data servers |
| `SORT` | implemented |  |
| `SORTBY` | implemented |  |
| `TAKE` | implemented |  |
| `TOCOL` | implemented |  |
| `TOROW` | implemented |  |
| `TRANSPOSE` | implemented |  |
| `TRIMRANGE` | implemented |  |
| `UNIQUE` | implemented |  |
| `VLOOKUP` | implemented |  |
| `VSTACK` | implemented |  |
| `WRAPCOLS` | implemented |  |
| `WRAPROWS` | implemented |  |
| `XLOOKUP` | implemented |  |
| `XMATCH` | implemented |  |

### Math and trigonometry

| Function | Status | Note |
|---|---|---|
| `ABS` | implemented |  |
| `ACOS` | implemented |  |
| `ACOSH` | implemented |  |
| `ACOT` | implemented |  |
| `ACOTH` | implemented |  |
| `AGGREGATE` | implemented |  |
| `ARABIC` | implemented |  |
| `ASIN` | implemented |  |
| `ASINH` | implemented |  |
| `ATAN` | implemented |  |
| `ATAN2` | implemented |  |
| `ATANH` | implemented |  |
| `BASE` | implemented |  |
| `CEILING` | implemented |  |
| `CEILING.MATH` | implemented |  |
| `CEILING.PRECISE` | implemented |  |
| `COMBIN` | implemented |  |
| `COMBINA` | implemented |  |
| `COS` | implemented |  |
| `COSH` | implemented |  |
| `COT` | implemented |  |
| `COTH` | implemented |  |
| `CSC` | implemented |  |
| `CSCH` | implemented |  |
| `DECIMAL` | implemented |  |
| `DEGREES` | implemented |  |
| `EVEN` | implemented |  |
| `EXP` | implemented |  |
| `FACT` | implemented |  |
| `FACTDOUBLE` | implemented |  |
| `FLOOR` | implemented |  |
| `FLOOR.MATH` | implemented |  |
| `FLOOR.PRECISE` | implemented |  |
| `GCD` | implemented |  |
| `INT` | implemented |  |
| `ISO.CEILING` | implemented |  |
| `LCM` | implemented |  |
| `LN` | implemented |  |
| `LOG` | implemented |  |
| `LOG10` | implemented |  |
| `MDETERM` | implemented |  |
| `MINVERSE` | implemented |  |
| `MMULT` | implemented |  |
| `MOD` | implemented |  |
| `MROUND` | implemented |  |
| `MULTINOMIAL` | implemented |  |
| `MUNIT` | implemented |  |
| `ODD` | implemented |  |
| `PERCENTOF` | implemented |  |
| `PI` | implemented |  |
| `POWER` | implemented |  |
| `PRODUCT` | implemented |  |
| `QUOTIENT` | implemented |  |
| `RADIANS` | implemented |  |
| `RAND` | implemented |  |
| `RANDARRAY` | implemented |  |
| `RANDBETWEEN` | implemented |  |
| `ROMAN` | implemented |  |
| `ROUND` | implemented |  |
| `ROUNDDOWN` | implemented |  |
| `ROUNDUP` | implemented |  |
| `SEC` | implemented |  |
| `SECH` | implemented |  |
| `SERIESSUM` | implemented |  |
| `SEQUENCE` | implemented |  |
| `SIGN` | implemented |  |
| `SIN` | implemented |  |
| `SINH` | implemented |  |
| `SQRT` | implemented |  |
| `SQRTPI` | implemented |  |
| `SUBTOTAL` | implemented |  |
| `SUM` | implemented |  |
| `SUMIF` | implemented |  |
| `SUMIFS` | implemented |  |
| `SUMPRODUCT` | implemented |  |
| `SUMSQ` | implemented |  |
| `SUMX2MY2` | implemented |  |
| `SUMX2PY2` | implemented |  |
| `SUMXMY2` | implemented |  |
| `TAN` | implemented |  |
| `TANH` | implemented |  |
| `TRUNC` | implemented |  |

### Statistical

| Function | Status | Note |
|---|---|---|
| `AVEDEV` | implemented |  |
| `AVERAGE` | implemented |  |
| `AVERAGEA` | implemented |  |
| `AVERAGEIF` | implemented |  |
| `AVERAGEIFS` | implemented |  |
| `BETA.DIST` | implemented |  |
| `BETA.INV` | implemented |  |
| `BINOM.DIST` | implemented |  |
| `BINOM.DIST.RANGE` | implemented |  |
| `BINOM.INV` | implemented |  |
| `CHISQ.DIST` | implemented |  |
| `CHISQ.DIST.RT` | implemented |  |
| `CHISQ.INV` | implemented |  |
| `CHISQ.INV.RT` | implemented |  |
| `CHISQ.TEST` | implemented |  |
| `CONFIDENCE.NORM` | implemented |  |
| `CONFIDENCE.T` | implemented |  |
| `CORREL` | implemented |  |
| `COUNT` | implemented |  |
| `COUNTA` | implemented |  |
| `COUNTBLANK` | implemented |  |
| `COUNTIF` | implemented |  |
| `COUNTIFS` | implemented |  |
| `COVARIANCE.P` | implemented |  |
| `COVARIANCE.S` | implemented |  |
| `DEVSQ` | implemented |  |
| `EXPON.DIST` | implemented |  |
| `F.DIST` | implemented |  |
| `F.DIST.RT` | implemented |  |
| `F.INV` | implemented |  |
| `F.INV.RT` | implemented |  |
| `F.TEST` | implemented |  |
| `FISHER` | implemented |  |
| `FISHERINV` | implemented |  |
| `FORECAST` | implemented |  |
| `FORECAST.ETS` | **missing** | Not shipped: Excel's AAA triple exponential smoothing fits its parameters with an undocumented optimiser, so results cannot be matched without reference values. |
| `FORECAST.ETS.CONFINT` | **missing** | As FORECAST.ETS. |
| `FORECAST.ETS.SEASONALITY` | **missing** | As FORECAST.ETS. |
| `FORECAST.ETS.STAT` | **missing** | As FORECAST.ETS. |
| `FORECAST.LINEAR` | implemented |  |
| `FREQUENCY` | implemented |  |
| `GAMMA` | implemented |  |
| `GAMMA.DIST` | implemented |  |
| `GAMMA.INV` | implemented |  |
| `GAMMALN` | implemented |  |
| `GAMMALN.PRECISE` | implemented |  |
| `GAUSS` | implemented |  |
| `GEOMEAN` | implemented |  |
| `GROWTH` | implemented |  |
| `HARMEAN` | implemented |  |
| `HYPGEOM.DIST` | implemented |  |
| `INTERCEPT` | implemented |  |
| `KURT` | implemented |  |
| `LARGE` | implemented |  |
| `LINEST` | implemented |  |
| `LOGEST` | implemented |  |
| `LOGNORM.DIST` | implemented |  |
| `LOGNORM.INV` | implemented |  |
| `MAX` | implemented |  |
| `MAXA` | implemented |  |
| `MAXIFS` | implemented |  |
| `MEDIAN` | implemented |  |
| `MIN` | implemented |  |
| `MINA` | implemented |  |
| `MINIFS` | implemented |  |
| `MODE.MULT` | implemented |  |
| `MODE.SNGL` | implemented |  |
| `NEGBINOM.DIST` | implemented |  |
| `NORM.DIST` | implemented |  |
| `NORM.INV` | implemented |  |
| `NORM.S.DIST` | implemented |  |
| `NORM.S.INV` | implemented |  |
| `PEARSON` | implemented |  |
| `PERCENTILE.EXC` | implemented |  |
| `PERCENTILE.INC` | implemented |  |
| `PERCENTRANK.EXC` | implemented |  |
| `PERCENTRANK.INC` | implemented |  |
| `PERMUT` | implemented |  |
| `PERMUTATIONA` | implemented |  |
| `PHI` | implemented |  |
| `POISSON.DIST` | implemented |  |
| `PROB` | implemented |  |
| `QUARTILE.EXC` | implemented |  |
| `QUARTILE.INC` | implemented |  |
| `RANK.AVG` | implemented |  |
| `RANK.EQ` | implemented |  |
| `RSQ` | implemented |  |
| `SKEW` | implemented |  |
| `SKEW.P` | implemented |  |
| `SLOPE` | implemented |  |
| `SMALL` | implemented |  |
| `STANDARDIZE` | implemented |  |
| `STDEV.P` | implemented |  |
| `STDEV.S` | implemented |  |
| `STDEVA` | implemented |  |
| `STDEVPA` | implemented |  |
| `STEYX` | implemented |  |
| `T.DIST` | implemented |  |
| `T.DIST.2T` | implemented |  |
| `T.DIST.RT` | implemented |  |
| `T.INV` | implemented |  |
| `T.INV.2T` | implemented |  |
| `T.TEST` | implemented |  |
| `TREND` | implemented |  |
| `TRIMMEAN` | implemented |  |
| `VAR.P` | implemented |  |
| `VAR.S` | implemented |  |
| `VARA` | implemented |  |
| `VARPA` | implemented |  |
| `WEIBULL.DIST` | implemented |  |
| `Z.TEST` | implemented |  |

### Text

| Function | Status | Note |
|---|---|---|
| `ARRAYTOTEXT` | implemented |  |
| `ASC` | implemented |  |
| `BAHTTEXT` | implemented |  |
| `CHAR` | implemented |  |
| `CLEAN` | implemented |  |
| `CODE` | implemented |  |
| `CONCAT` | implemented |  |
| `CONCATENATE` | implemented |  |
| `DBCS` | implemented |  |
| `DOLLAR` | implemented |  |
| `EXACT` | implemented |  |
| `FIND` | implemented |  |
| `FINDB` | implemented |  |
| `FIXED` | implemented |  |
| `LEFT` | implemented |  |
| `LEFTB` | implemented |  |
| `LEN` | implemented |  |
| `LENB` | implemented |  |
| `LOWER` | implemented |  |
| `MID` | implemented |  |
| `MIDB` | implemented |  |
| `NUMBERVALUE` | implemented |  |
| `PHONETIC` | **missing** | Follow-up: needs furigana metadata, which vastgrid does not store. |
| `PROPER` | implemented |  |
| `REGEXEXTRACT` | implemented |  |
| `REGEXREPLACE` | implemented |  |
| `REGEXTEST` | implemented |  |
| `REPLACE` | implemented |  |
| `REPLACEB` | implemented |  |
| `REPT` | implemented |  |
| `RIGHT` | implemented |  |
| `RIGHTB` | implemented |  |
| `SEARCH` | implemented |  |
| `SEARCHB` | implemented |  |
| `SUBSTITUTE` | implemented |  |
| `T` | implemented |  |
| `TEXT` | implemented |  |
| `TEXTAFTER` | implemented |  |
| `TEXTBEFORE` | implemented |  |
| `TEXTJOIN` | implemented |  |
| `TEXTSPLIT` | implemented |  |
| `TRIM` | implemented |  |
| `UNICHAR` | implemented |  |
| `UNICODE` | implemented |  |
| `UPPER` | implemented |  |
| `VALUE` | implemented |  |
| `VALUETOTEXT` | implemented |  |

### Web

| Function | Status | Note |
|---|---|---|
| `ENCODEURL` | implemented |  |
| `FILTERXML` | unsupported by design | needs an XML/XPath engine; web-oriented |
| `WEBSERVICE` | unsupported by design | network access |

### Other (add-in, data-type, AI)

| Function | Status | Note |
|---|---|---|
| `CALL` | unsupported by design | external DLL |
| `COPILOT` | unsupported by design | cloud AI |
| `DETECTLANGUAGE` | unsupported by design | cloud service |
| `EUROCONVERT` | unsupported by design | add-in |
| `FIELDVALUE` | unsupported by design | linked data types |
| `IMAGE` | unsupported by design | in-cell pictures |
| `PY` | unsupported by design | Python in Excel |
| `REGISTER.ID` | unsupported by design | external DLL |
| `STOCKHISTORY` | unsupported by design | online data |
| `TRANSLATE` | unsupported by design | cloud service |

### Not in the Excel reference

`ANCHORARRAY` (the spill reference `A1#`) and `SINGLE` (the `@` operator) are forms of the parser and evaluator, not registered functions and not worksheet functions in the Excel reference; they are only listed in the `_xlfn.` prefix table for round-tripping.

## Notes on newer functions

* **REGEXTEST / REGEXEXTRACT / REGEXREPLACE** use the Rust `regex` crate, not PCRE2. Backreferences, lookahead/lookbehind, atomic groups and possessive quantifiers are unsupported and give `#VALUE!`; so do patterns over 4096 characters or too large to compile. `\d \w \s \b` are Unicode-aware, and `$` matches only at the very end of the text. Matching is linear-time, so pathological patterns cannot hang a recalculation. Replacement text understands `$0`..`$99`, `${n}`, `${name}` and `$$`; a group the pattern lacks is `#VALUE!`, and a result past 32,767 UTF-16 units fails as soon as it grows that large. `REGEXEXTRACT` mode 1 returns a column and mode 2 a row (both unverified against Excel); modes 1 and 2 give `#VALUE!` for array or multi-cell text/pattern/case arguments, mode 0 lifts over them.
* **ISFORMULA / FORMULATEXT** read formulas through `EvalCtx::formula_text` (default `None`; `vg-formula` implements it for engine cells and prints the parsed formula, so `=a1*10` shows as `=A1*10`). Unverified: cells of a spill range other than the anchor report no formula (ISFORMULA FALSE, FORMULATEXT `#N/A`); Excel likely reports the anchor's formula.
* **BAHTTEXT** reads the amount rounded to whole satang in Thai (`ลบ` for negatives, `ถ้วน` without satang, groups of six digits joined by `ล้าน`); magnitudes of 1E15 and above give `#VALUE!` (unverified).
* **TRIMRANGE** returns the trimmed values as an array; the `.:.` reference operators are not supported.
* **ODDLPRICE / ODDLYIELD / ODDFPRICE / ODDFYIELD** follow the quasi-coupon formulas of the Excel documentation (checked against its examples for bases 0 and 1; other bases are round-trip tested only).
* **IMPOWER** uses the polar form for every exponent, so results carry the same last-digit noise as Excel (`IMPOWER("2+3i",3)` = `-46+9.00000000000001i`).
