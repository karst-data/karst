-- Tier-1 pure-SQL AST macro definitions
MACRO safe_div(num, den) AS
  CASE WHEN @den = 0 OR @den IS NULL THEN NULL ELSE @num / @den END;
