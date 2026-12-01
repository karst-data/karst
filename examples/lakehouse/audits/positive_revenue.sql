AUDIT (
  name positive_revenue
);

SELECT *
FROM @this_model
WHERE avg_item_price < 0;
